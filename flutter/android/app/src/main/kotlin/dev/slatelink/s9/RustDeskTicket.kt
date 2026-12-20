package dev.slatelink.s9

import java.io.File
import javax.crypto.Mac
import javax.crypto.spec.SecretKeySpec

/** Private Android cache file received from a secured RustDesk file session. */
internal object RustDeskTicket {
    fun read(cache: File, path: String, host: String): String? {
        val file = File(path).canonicalFile
        val dir = file.parentFile ?: return null
        if (dir.parentFile != cache.canonicalFile || !dir.name.startsWith("rustlink-") ||
            file.name != "invite" || file.length() !in 1L..512L) return null
        val parts = file.readText().trim().split(" ")
        if (parts.size != 4 || parts[0] != "RL1" || !host.equals(parts[1], true) ||
            !parts[2].matches(Regex("[a-f0-9]{32}")) || !parts[3].matches(Regex("[a-f0-9]{64}"))) return null
        return "RL1:${parts[2]}:${parts[3]}"
    }

    fun device(key: String) = if (key.startsWith("RL1:")) " device=" + key.split(':')[1] else ""

    fun sign(key: String, text: String): String = Mac.getInstance("HmacSHA256").apply {
        init(SecretKeySpec(key.substringAfterLast(':').toByteArray(), "HmacSHA256"))
    }.doFinal(text.toByteArray()).joinToString("") { "%02x".format(it) }

    fun hello(key: String, send: (String) -> String): String {
        if (!key.startsWith("RL1:")) return send(if (key.isEmpty()) "HELLO 1" else "HELLO 1 token=$key")
        val response = send("HELLO 1" + device(key))
        if (!response.matches(Regex("CHALLENGE [a-f0-9]{64}"))) return "ERR"
        return send("AUTH " + sign(key, "control:" + response.substringAfter(' ')))
    }
}
