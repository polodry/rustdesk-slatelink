package dev.slatelink.s9

import android.content.Context
import android.content.SharedPreferences
import android.content.pm.PackageManager
import android.provider.Settings as AndroidSettings
import android.util.Log

/**
 * While SlateLink is in front, switch off the Samsung / Android gestures that steal touches from
 * it (they run above every app, pinned or not), and put every one back exactly as it was the
 * moment SlateLink leaves the screen. Originals are kept in prefs, so even if the app is killed
 * they're restored on the next start/leave.
 *
 * Needs WRITE_SECURE_SETTINGS, which only adb can grant (once):
 *   adb shell pm grant dev.slatelink.s9 android.permission.WRITE_SECURE_SETTINGS
 * Without it nothing changes (and the status pill says how to enable it).
 *
 * Not blockable by any app: the top swipe (status bar) and the bottom swipe (home). Pinning
 * already keeps those from leaving SlateLink.
 */
object GestureGuard {
    private enum class Ns { GLOBAL, SECURE }
    private data class Key(val ns: Ns, val name: String, val wanted: String, val what: String)

    private val KEYS = listOf(
        // S Pen strokes never trigger Back/Home.
        Key(Ns.GLOBAL, "navigation_bar_block_gestures_with_spen", "1", "S Pen edge gestures"),
        // "Swipe from bottom" style: no Back swipes from the left/right screen edges.
        Key(Ns.GLOBAL, "navigation_bar_gesture_detail_type", "0", "side-edge Back swipes"),
        // That gesture style shows three hint bars (Back/Home/Recents): hide the hints.
        Key(Ns.GLOBAL, "navigation_bar_gesture_hint", "0", "gesture hint bars"),
        // Samsung's 3- and 4-finger gestures: those swipes belong to the PC's touchpad.
        Key(Ns.GLOBAL, "three_finger_gesture", "0", "3-finger gestures"),
        Key(Ns.GLOBAL, "four_finger_gesture", "0", "4-finger gestures"),
        // Edge panel handle on the screen edge.
        Key(Ns.SECURE, "edge_enable", "0", "edge panels"),
        Key(Ns.GLOBAL, "edge_enable", "0", "edge panels"),
    )
    private const val PREF_PREFIX = "gesture_guard_original:"
    private const val TAG = "SlateLinkGestures"

    fun canWrite(ctx: Context) =
        ctx.checkSelfPermission(android.Manifest.permission.WRITE_SECURE_SETTINGS) == PackageManager.PERMISSION_GRANTED

    private fun read(ctx: Context, k: Key): String? = when (k.ns) {
        Ns.GLOBAL -> AndroidSettings.Global.getString(ctx.contentResolver, k.name)
        Ns.SECURE -> AndroidSettings.Secure.getString(ctx.contentResolver, k.name)
    }

    private fun write(ctx: Context, k: Key, value: String): Boolean = runCatching {
        when (k.ns) {
            Ns.GLOBAL -> AndroidSettings.Global.putString(ctx.contentResolver, k.name, value)
            Ns.SECURE -> AndroidSettings.Secure.putString(ctx.contentResolver, k.name, value)
        }
    }.getOrElse { Log.w(TAG, "Can't set ${k.name}: ${it.message}"); false }

    private fun prefKey(k: Key) = PREF_PREFIX + k.ns + ":" + k.name

    /** SlateLink is in front: block. Returns false if the permission is missing. */
    fun engage(ctx: Context, prefs: SharedPreferences): Boolean {
        if (!canWrite(ctx)) return false
        val edit = prefs.edit()
        val blocked = mutableListOf<String>()
        for (k in KEYS) {
            val current = read(ctx, k) ?: continue // not on this device
            if (current == k.wanted) continue
            // Remember the user's value only once (a crash mid-way must not overwrite it).
            if (!prefs.contains(prefKey(k))) edit.putString(prefKey(k), current)
            if (write(ctx, k, k.wanted)) blocked += k.what
        }
        edit.commit() // before anything else can happen: these are the user's real settings
        if (blocked.isNotEmpty()) Log.i(TAG, "Blocked while SlateLink is open: ${blocked.distinct().joinToString()}")
        return true
    }

    /** SlateLink left the screen (or blocking was switched off): put everything back. */
    fun release(ctx: Context, prefs: SharedPreferences) {
        val saved = KEYS.filter { prefs.contains(prefKey(it)) }
        if (saved.isEmpty() || !canWrite(ctx)) return
        val edit = prefs.edit()
        for (k in saved) {
            val original = prefs.getString(prefKey(k), null) ?: continue
            if (write(ctx, k, original)) edit.remove(prefKey(k))
        }
        edit.commit()
        Log.i(TAG, "Android gestures restored")
    }
}
