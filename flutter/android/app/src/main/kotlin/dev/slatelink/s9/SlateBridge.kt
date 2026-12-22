package dev.slatelink.s9

import java.net.InetSocketAddress
import java.net.Socket
import java.security.SecureRandom
import kotlin.concurrent.thread
import android.app.Activity
import android.content.Intent
import io.flutter.plugin.common.BinaryMessenger
import io.flutter.plugin.common.MethodChannel

internal object SlateAgent {
    fun probe(host: String, address: String, key: String): String {
        if (key.isBlank() || host.isBlank()) return "unpaired"
        if (!android.util.Patterns.IP_ADDRESS.matcher(address).matches()) return "offline"
        fun hex(bytes: ByteArray) = bytes.joinToString("") { "%02x".format(it) }
        val nonce = hex(ByteArray(16).also { SecureRandom().nextBytes(it) })
        fun sign(text: String) = RustDeskTicket.sign(key, text)
        return Socket().use { socket ->
            socket.connect(InetSocketAddress(address, 7423), 800)
            socket.soTimeout = 1800
            val proof = sign("probe:$nonce")
            socket.getOutputStream().write("HELLO 1 probe=$nonce proof=$proof${RustDeskTicket.device(key)}\n".toByteArray())
            val input = socket.getInputStream()
            val reply = StringBuilder()
            while (reply.length < 320) {
                val ch = input.read()
                if (ch < 0 || ch == 10) break
                reply.append(ch.toChar())
            }
            if (reply.toString().trim() == "ERR unauthorized") return@use "unpaired"
            val parts = reply.toString().trim().split(" ")
            if (parts.size != 3 || !parts[1].equals(host, true)) return@use "offline"
            val (state, name, tag) = parts
            if (tag == sign("$state:$nonce:$name")) state else "offline"
        }
    }
}

/** Never pass the agent's pairing token or other private preferences to Flutter. */
internal class SlateBridge(private val activity: Activity) {
    private var staged: Pair<String, String>? = null
    private val request = 0x534c
    private var pending: MethodChannel.Result? = null
    private val flags = setOf("use_usb","aspect_fit","palm_rejection","touch_enabled","touchpad_mode",
        "forward_input","audio_enabled","mic_enabled","pc_auto","direct_mode","pin_app","clipboard",
        "block_gestures","game_mode","gamepad")
    private val strings = setOf("host_ip","pc_name","pc_mode","rustdesk_id","engine","profiles","stream_modes")

    // Only the local ADB tunnel can return a new agent key. Never expose it to Dart.
    private fun pairUsb(): String = Socket().use { socket ->
        socket.connect(InetSocketAddress("127.0.0.1", SlateLinkConst.CONTROL_PORT), 800)
        socket.soTimeout = 2500
        socket.getOutputStream().write("HELLO 1\n".toByteArray())
        val reply = socket.getInputStream().bufferedReader().readLine().orEmpty()
        check(reply.startsWith("OK "))
        val host = reply.split(' ').first { it.startsWith("host=") }.drop(5)
        val key = reply.split(' ').first { it.startsWith("token=") }.drop(6)
        check(host.isNotBlank() && key.isNotBlank())
        Settings.prefs(activity).edit().putString("agent:$host", key).remove("forgotten:${host.lowercase()}").apply()
        host
    }

    fun register(messenger: BinaryMessenger) {
        MethodChannel(messenger, "slatelink/session").setMethodCallHandler { call, result ->
            val prefs = Settings.prefs(activity)
            val oldHost = prefs.getString("pc_name", "").orEmpty()
            if (!prefs.contains("migrated_agents")) {
                val edit = prefs.edit().putBoolean("migrated_agents", true)
                if (oldHost.isNotBlank() && prefs.contains("pc_token"))
                    edit.putString("agent:$oldHost", prefs.getString("pc_token", null))
                edit.apply()
            }
            when (call.method) {
                "pairUsb" -> thread(name = "SlatePair") {
                    val name = runCatching { pairUsb() }.getOrNull()
                    activity.runOnUiThread { result.success(name) }
                }
                "commitRustDesk" -> {
                    val id = call.argument<String>("rustdesk_id").orEmpty()
                    val host = call.argument<String>("pc_name").orEmpty().lowercase()
                    val entry = staged
                    staged = null
                    if (pending == null && entry != null && entry.first == "rd:$id:$host") {
                        prefs.edit().putString(entry.first, entry.second).apply()
                        result.success(true)
                    } else result.success(false)
                }
                "discardRustDesk" -> { staged = null; result.success(null) }
                "forgetRustDesk" -> {
                    val id = call.arguments as String
                    val edit = prefs.edit()
                    prefs.all.keys.filter { it.startsWith("rd:$id:") }.forEach { edit.remove(it) }
                    if (prefs.getString("active_rd", "") == id)
                        edit.remove("pc_token").remove("active_rd").remove("host_ip_name")
                    edit.apply()
                    result.success(null)
                }
                "forget" -> {
                    val name = call.arguments as String
                    val edit = prefs.edit().putBoolean("forgotten:${name.lowercase()}", true)
                    prefs.all.keys.filter { it.equals("agent:$name", true) }.forEach { edit.remove(it) }
                    if (oldHost.equals(name, true)) edit.remove("pc_token").remove("host_ip_name")
                    edit.apply()
                    result.success(null)
                }
                "prepare", "verifyRustDesk" -> {
                    val pairing = call.method == "verifyRustDesk"
                    val id = call.argument<String>("rustdesk_id").orEmpty().replace(" ", "")
                    val path = call.argument<String>("invite").orEmpty()
                    val host = call.argument<String>("pc_name").orEmpty()
                    val ip = call.argument<String>("host_ip").orEmpty()
                    val usb = call.argument<Boolean>("use_usb") == true
                    if (pending != null || host.isBlank()) {
                        result.success(if (pending != null) "busy" else "unpaired")
                        return@setMethodCallHandler
                    }
                    // Older installations shared a key across PCs. Try only a nonce
                    // proof, never a bearer token, until the named PC proves possession.
                    val saved = prefs.all.filterKeys { it.startsWith("agent:") }
                    val own = saved.keys.firstOrNull { it.equals("agent:$host", true) }
                    val forgotten = "forgotten:${host.lowercase()}"
                    val slot = "rd:$id:${host.lowercase()}"
                    val linked = if (id.isNotEmpty()) prefs.getString(slot, null) else null
                    val keys = if (pairing) {
                        val invite = runCatching { RustDeskTicket.read(activity.cacheDir, path, host) }.getOrNull()
                        if (invite == null || !id.matches(Regex("[0-9]{6,16}"))) {
                            result.success("invalid")
                            return@setMethodCallHandler
                        }
                        listOf(invite)
                    } else if (linked != null && !usb) listOf(linked)
                        else if (call.argument<String>("engine") == "auto" && !usb) emptyList()
                        else if (prefs.getBoolean(forgotten, false)) emptyList()
                        else if (own != null) listOfNotNull(saved[own] as? String)
                        else saved.values.filterIsInstance<String>().distinct().take(8)
                    thread(name = "SlatePrepare") {
                        var target = if (usb) "127.0.0.1" else ip
                        var key = ""
                        var rejected = false
                        fun checkHost(): String {
                            for (candidate in keys) {
                                val state = runCatching { SlateAgent.probe(host, target, candidate) }.getOrNull()
                                if (state == "unpaired") rejected = true
                                if (state == "ready" || state == "locked") {
                                    key = candidate
                                    return state
                                }
                            }
                            return if (keys.isEmpty() || rejected) "unpaired" else "offline"
                        }
                        var state = checkHost()
                        if (!usb && key.isEmpty() && keys.isNotEmpty()) {
                            val discovery = PcDiscovery(activity)
                            try {
                                discovery.start()
                                discovery.setActive(true)
                                Thread.sleep(1600)
                                discovery.best(false, null, host)?.let {
                                    target = it
                                    state = checkHost()
                                }
                            } finally { discovery.stop() }
                        }
                        activity.runOnUiThread {
                            if (pairing) {
                                staged = if (state == "ready" && pending == null) slot to key else null
                                result.success(state)
                                return@runOnUiThread
                            }
                            val isLinked = linked != null && linked == key && prefs.getString(slot, null) == key
                            val stillSaved = prefs.all.any { (k, v) -> k.startsWith("agent:") && v == key }
                            if (state == "ready" && pending == null && (isLinked || (stillSaved && !prefs.getBoolean(forgotten, false)))) {
                                prefs.edit().putString("active_rd", if (isLinked) id else "").putString("pc_name", host).putString("pc_token", key)
                                    .putString("host_ip", if (usb) ip else target)
                                    .putString("host_ip_name", if (usb) "" else host)
                                    .putBoolean("pc_auto", true).putBoolean("use_usb", usb)
                                    .putBoolean("verified_target", true).apply()
                                result.success(state)
                            } else result.success(if (state == "ready") "busy" else state)
                        }
                    }
                }
                "probe" -> {
                    val host = call.arguments as? String ?: ""
                    thread(name = "SlateReadiness") {
                        val settings = Settings.load(prefs)
                        val address = if (settings.useUsb) "127.0.0.1" else settings.hostIp
                        val key = if (settings.pcName.equals(host, true)) prefs.getString("pc_token", "").orEmpty() else ""
                        val state = runCatching { SlateAgent.probe(host, address, key) }.getOrDefault("offline")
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
