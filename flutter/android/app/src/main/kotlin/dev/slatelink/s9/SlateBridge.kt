package dev.slatelink.s9

import java.net.InetSocketAddress
import java.net.Socket
import java.security.SecureRandom
import javax.crypto.Mac
import javax.crypto.spec.SecretKeySpec
import kotlin.concurrent.thread
import android.app.Activity
import android.content.Intent
import io.flutter.plugin.common.BinaryMessenger
import io.flutter.plugin.common.MethodChannel

/** Never pass the agent's pairing token or other private preferences to Flutter. */
internal class SlateBridge(private val activity: Activity) {
    private val request = 0x534c
    private var pending: MethodChannel.Result? = null
    private val flags = setOf("use_usb","aspect_fit","palm_rejection","touch_enabled","touchpad_mode",
        "forward_input","audio_enabled","mic_enabled","pc_auto","direct_mode","pin_app","clipboard",
        "block_gestures","game_mode","gamepad")
    private val strings = setOf("host_ip","pc_name","pc_mode","rustdesk_id","engine")

    private fun probe(host: String): String {
        val prefs = Settings.prefs(activity)
        val settings = Settings.load(prefs)
        val key = prefs.getString("pc_token", null) ?: return "unpaired"
        if (key.isBlank() || host.isBlank()) return "unpaired"
        val address = if (settings.useUsb) "127.0.0.1" else settings.hostIp
        if (!android.util.Patterns.IP_ADDRESS.matcher(address).matches()) return "offline"
        fun hex(bytes: ByteArray) = bytes.joinToString("") { "%02x".format(it) }
        val nonce = hex(ByteArray(16).also { SecureRandom().nextBytes(it) })
        fun sign(text: String) = hex(Mac.getInstance("HmacSHA256").apply {
            init(SecretKeySpec(key.toByteArray(), "HmacSHA256"))
        }.doFinal(text.toByteArray()))
        return Socket().use { socket ->
            socket.connect(InetSocketAddress(address, 7423), 800)
            socket.soTimeout = 1800
            val proof = sign("probe:$nonce")
            socket.getOutputStream().write("HELLO 1 probe=$nonce proof=$proof\n".toByteArray())
            val input = socket.getInputStream()
            val reply = StringBuilder()
            while (reply.length < 320) {
                val ch = input.read()
                if (ch < 0 || ch == 10) break
                reply.append(ch.toChar())
            }
            val parts = reply.toString().trim().split(" ")
            if (parts.size != 3 || !parts[1].equals(host, true)) return@use "offline"
            val (state, name, tag) = parts
            if (tag == sign("$state:$nonce:$name")) state else "offline"
        }
    }

    fun register(messenger: BinaryMessenger) {
        MethodChannel(messenger, "slatelink/session").setMethodCallHandler { call, result ->
            val prefs = Settings.prefs(activity)
            when (call.method) {
                "probe" -> {
                    val host = call.arguments as? String ?: ""
                    thread(name = "SlateReadiness") {
                        val state = runCatching { probe(host) }.getOrDefault("offline")
                        activity.runOnUiThread { result.success(state) }
                    }
                }
                "stop" -> {
                    if (pending != null) activity.finishActivity(request)
                    result.success(null)
                }
                "read" -> result.success(prefs.all.filterKeys { it in flags || it in strings })
                "save" -> {
                    val changes = call.arguments as? Map<*, *> ?: emptyMap<Any, Any>()
                    val edit = prefs.edit()
                    for ((key, value) in changes) {
                        if (key !is String) continue
                        if (key in flags && value is Boolean) edit.putBoolean(key, value)
                        if (key in strings && value is String) edit.putString(key, value.trim())
                    }
                    if (changes.containsKey("host_ip") || changes.containsKey("pc_name"))
                        edit.remove("host_ip_name")
                    edit.apply()
                    result.success(null)
                }
                "start" -> {
                    if (pending != null) {
                        result.error("busy", "SlateLink is already running", null)
                    } else {
                        pending = result
                        try {
                            activity.startActivityForResult(Intent(activity, MainActivity::class.java)
                                .putExtra("allowFallback", call.arguments == true), request)
                        } catch (e: RuntimeException) {
                            pending = null
                            result.error("start", e.message, null)
                        }
                    }
                }
                else -> result.notImplemented()
            }
        }
    }

    fun onResult(code: Int, result: Int): Boolean {
        if (code != request) return false
        val reply = pending
        pending = null
        reply?.success(result == Activity.RESULT_FIRST_USER)
        return true
    }
}
