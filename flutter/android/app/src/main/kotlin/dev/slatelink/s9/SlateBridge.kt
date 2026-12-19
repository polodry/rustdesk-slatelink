package dev.slatelink.s9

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

    fun register(messenger: BinaryMessenger) {
        MethodChannel(messenger, "slatelink/session").setMethodCallHandler { call, result ->
            val prefs = Settings.prefs(activity)
            when (call.method) {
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
