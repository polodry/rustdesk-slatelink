package dev.sba3.s9

import android.content.Context
import android.content.SharedPreferences

/** Everything the user can set, loaded and saved in one place. Immutable: changes = new copy. */
data class Settings(
    val useUsb: Boolean = true,
    /** Fallback PC address for Wi-Fi; normally the PC is found automatically. */
    val hostIp: String = "192.168.1.10",
    val aspectFit: Boolean = true,
    val palmRejection: Boolean = true,
    val touchEnabled: Boolean = true,
    val touchpadMode: Boolean = true,
    val forwardInput: Boolean = true,
    val audioEnabled: Boolean = true,
    /** Send the tablet's microphone to the PC ("Sba3 Tablet Mic" there). */
    val micEnabled: Boolean = false,
    /** Start/stop Sba3 on the PC from this app (via the PC agent). */
    val pcAuto: Boolean = true,
    /** "pc" (use the panel's setting), "mirror", "extend" or "pen_only". */
    val pcMode: String = "pc",
    /** Wi-Fi only: the tablet hosts a Wi-Fi Direct network and the laptop joins it. */
    val directMode: Boolean = false,
    /** Pin the app (Android screen pinning): accidental Home / Recents swipes can't leave it. */
    val pinApp: Boolean = true,
    /** Share the clipboard with the PC (text and images, both ways). */
    val clipboard: Boolean = true,
    /** While Sba3 is in front, switch off Android/Samsung gestures that steal touches. */
    val blockGestures: Boolean = true,
    /** Game mode: the PC scales the stream down to 1280x800 so its CPU encoder keeps up at 120
     *  fps next to a game (120 Hz and the other speed-ups are always on; this is only the
     *  resolution drop). */
    val gameMode: Boolean = false,
    /** Forward game controllers connected to the tablet (the PC sees Xbox controllers). */
    val gamepad: Boolean = true,
    /** Which PC to use over Wi-Fi, by name (its hostname); "" = whichever is found. */
    val pcName: String = "",
    /** Name of the PC that [hostIp] belongs to ("" = unknown). */
    val hostIpName: String = "",
) {
    /** Direct link applies only to Wi-Fi. */
    val wantDirect: Boolean get() = directMode && !useUsb

    fun save(prefs: SharedPreferences) {
        prefs.edit()
            .putBoolean(K_USB, useUsb)
            .putString(K_HOST, hostIp)
            .putBoolean(K_ASPECT, aspectFit)
            .putBoolean(K_PALM, palmRejection)
            .putBoolean(K_TOUCH, touchEnabled)
            .putBoolean(K_TOUCHPAD, touchpadMode)
            .putBoolean(K_FORWARD, forwardInput)
            .putBoolean(K_AUDIO, audioEnabled)
            .putBoolean(K_MIC, micEnabled)
            .putBoolean(K_PC_AUTO, pcAuto)
            .putString(K_PC_MODE, pcMode)
            .putBoolean(K_DIRECT, directMode)
            .putBoolean(K_PIN, pinApp)
            .putBoolean(K_CLIP, clipboard)
            .putBoolean(K_BLOCK_GESTURES, blockGestures)
            .putBoolean(K_GAME_MODE, gameMode)
            .putBoolean(K_GAMEPAD, gamepad)
            .putString(K_PC_NAME, pcName)
            .putString(K_HOST_NAME, hostIpName)
            .apply()
    }

    companion object {
        private const val K_USB = "use_usb"
        private const val K_HOST = "host_ip"
        private const val K_ASPECT = "aspect_fit"
        private const val K_PALM = "palm_rejection"
        private const val K_TOUCH = "touch_enabled"
        private const val K_TOUCHPAD = "touchpad_mode"
        private const val K_FORWARD = "forward_input"
        private const val K_AUDIO = "audio_enabled"
        private const val K_MIC = "mic_enabled"
        private const val K_PC_AUTO = "pc_auto"
        private const val K_PC_MODE = "pc_mode"
        private const val K_DIRECT = "direct_mode"
        private const val K_PIN = "pin_app"
        private const val K_CLIP = "clipboard"
        private const val K_BLOCK_GESTURES = "block_gestures"
        private const val K_GAME_MODE = "game_mode"
        private const val K_GAMEPAD = "gamepad"
        private const val K_PC_NAME = "pc_name"
        private const val K_HOST_NAME = "host_ip_name"
        private const val K_MOVED = "moved_to_sba3"

        val PC_MODES = listOf("pc", "mirror", "extend", "pen_only")

        @Synchronized
        fun prefs(context: Context): SharedPreferences {
            val prefs = context.getSharedPreferences("sba3", Context.MODE_PRIVATE)
            if (!prefs.contains(K_MOVED)) {
                // Settings and pairings saved before the rename to Sba3.
                val edit = prefs.edit().putBoolean(K_MOVED, true)
                for ((key, value) in context.getSharedPreferences("slatelink", Context.MODE_PRIVATE).all) {
                    when (value) {
                        is Boolean -> edit.putBoolean(key, value)
                        is Int -> edit.putInt(key, value)
                        is Long -> edit.putLong(key, value)
                        is Float -> edit.putFloat(key, value)
                        is String -> edit.putString(key, value)
                        is Set<*> -> edit.putStringSet(key, value.filterIsInstance<String>().toSet())
                    }
                }
                edit.commit()
            }
            return prefs
        }

        fun load(prefs: SharedPreferences): Settings {
            val d = Settings()
            return Settings(
                useUsb = prefs.getBoolean(K_USB, d.useUsb),
                hostIp = prefs.getString(K_HOST, d.hostIp) ?: d.hostIp,
                aspectFit = prefs.getBoolean(K_ASPECT, d.aspectFit),
                palmRejection = prefs.getBoolean(K_PALM, d.palmRejection),
                touchEnabled = prefs.getBoolean(K_TOUCH, d.touchEnabled),
                touchpadMode = prefs.getBoolean(K_TOUCHPAD, d.touchpadMode),
                forwardInput = prefs.getBoolean(K_FORWARD, d.forwardInput),
                audioEnabled = prefs.getBoolean(K_AUDIO, d.audioEnabled),
                micEnabled = prefs.getBoolean(K_MIC, d.micEnabled),
                pcAuto = prefs.getBoolean(K_PC_AUTO, d.pcAuto),
                pcMode = (prefs.getString(K_PC_MODE, d.pcMode) ?: d.pcMode).takeIf { it in PC_MODES } ?: "pc",
                directMode = prefs.getBoolean(K_DIRECT, d.directMode),
                pinApp = prefs.getBoolean(K_PIN, d.pinApp),
                clipboard = prefs.getBoolean(K_CLIP, d.clipboard),
                blockGestures = prefs.getBoolean(K_BLOCK_GESTURES, d.blockGestures),
                gameMode = prefs.getBoolean(K_GAME_MODE, d.gameMode),
                gamepad = prefs.getBoolean(K_GAMEPAD, d.gamepad),
                pcName = prefs.getString(K_PC_NAME, d.pcName) ?: "",
                hostIpName = prefs.getString(K_HOST_NAME, d.hostIpName) ?: "",
            )
        }
    }
}
