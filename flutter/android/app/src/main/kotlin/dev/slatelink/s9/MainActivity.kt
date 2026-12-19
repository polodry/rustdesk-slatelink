package dev.slatelink.s9

import android.app.Dialog
import android.content.Context
import android.graphics.Color
import android.hardware.input.InputManager
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.text.InputType
import android.util.Log
import android.view.DragEvent
import android.view.Gravity
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.WindowManager
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import androidx.activity.OnBackPressedCallback
import androidx.activity.enableEdgeToEdge
import androidx.appcompat.app.AppCompatActivity
import androidx.core.view.WindowCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.inputmethod.EditorInfoCompat
import androidx.core.view.inputmethod.InputConnectionCompat
import androidx.core.view.inputmethod.InputContentInfoCompat
import androidx.core.view.WindowInsetsControllerCompat

/** Device id Android uses for on-screen (IME) key events (KeyCharacterMap.VIRTUAL_KEYBOARD). */
private const val KeyCharacterMapVirtual = -1
private const val PALM_GRACE_MS = 400L

/**
 * The screen: shows the PC's picture, turns pen / fingers / keyboard / mouse into input frames,
 * and hosts the settings dialog. Everything that talks to the PC lives in [SlateLinkSession].
 */
class MainActivity : AppCompatActivity(), SurfaceHolder.Callback, SlateLinkSession.Listener {
    private lateinit var rootLayout: FrameLayout
    private lateinit var surfaceView: SurfaceView
    /** Input-only mode's static grid (over the input surface, which keeps focus). */
    private lateinit var inputGrid: InputGridView
    private lateinit var statusPill: LinearLayout
    private lateinit var statusDot: View
    private lateinit var statusText: TextView
    /** Shown while the PC is locked (GNOME shows no picture then): type the password here. */
    private lateinit var unlockPanel: LinearLayout
    /** Big centred message whenever the PC's picture isn't showing: says why, never just black. */
    private lateinit var stateCard: LinearLayout
    private lateinit var stateDot: View
    private lateinit var stateTitle: TextView
    private lateinit var stateSubtitle: TextView
    /** F-keys, Esc, arrows... and sticky modifiers, shown above the on-screen keyboard. */
    private lateinit var keyBar: android.widget.HorizontalScrollView
    private val stickyMods = linkedSetOf<Int>()
    private val modButtons = HashMap<Int, TextView>()
    private var unlockDismissed = false
    private lateinit var keyboardButton: TextView
    /** Always-there thin tab on the left edge: tap = show the pill and ⌨ button again. */
    private lateinit var revealHandle: FrameLayout
    private lateinit var keyCaptureView: KeyCaptureView
    private var activeSettingsDialog: Dialog? = null
    private var overlayVisibleTarget = true

    private lateinit var session: SlateLinkSession
    private lateinit var inputForwarder: InputForwarder
    private lateinit var gamepadForwarder: GamepadForwarder
    private lateinit var sPenBridge: SPenInputBridge

    /** Current settings (the session holds the same object; this is the screen's copy). */
    private var settings = Settings()
    private val forwardKbdMouse get() = settings.forwardInput
    private val touchEnabled get() = settings.touchEnabled
    private val palmRejection get() = settings.palmRejection
    private val aspectFit get() = settings.aspectFit

    private var lastStatus = SlateLinkSession.Status()
    private var softKeyboardActive = false
    private var lastBackMs = 0L
    private var videoWidth: Int = 2560
    private var videoHeight: Int = 1600

    private fun onDropped(ev: DragEvent) {
        val clip = ev.clipData ?: return
        val uris = (0 until clip.itemCount).mapNotNull { clip.getItemAt(it).uri }
        if (uris.isEmpty()) {
            Toast.makeText(this, "Only files can be dropped here (they go to the PC)", Toast.LENGTH_SHORT).show()
            return
        }
        // Lets SlateLink read the other app's files until they are sent.
        val perms = requestDragAndDropPermissions(ev)
        if (!session.sendDroppedFiles(uris) { runOnUiThread { perms?.release() } }) {
            perms?.release()
            Toast.makeText(this, "Turn on clipboard sharing to send files to the PC", Toast.LENGTH_LONG).show()
            return
        }
        Toast.makeText(this, "Sending ${uris.size} file(s) to the PC…", Toast.LENGTH_SHORT).show()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge() // Android 16 (API 36) edge-to-edge compliance
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        request120HzDisplayMode()
        enterImmersiveMode()
        // Typing on the on-screen keyboard must not resize/relayout the video.
        window.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_ADJUST_NOTHING)

        settings = Settings.load(Settings.prefs(this))
        session = SlateLinkSession(this, this)

        val send: (ByteArray) -> Unit = { frame -> session.sendInput(frame) }
        // Fingers are routed to InputForwarder, never to the pen bridge (it swallows strays).
        sPenBridge = SPenInputBridge(palmRejection = true, onEncodedPacket = send)
        inputForwarder = InputForwarder(send)
        gamepadForwarder = GamepadForwarder(send)
        applyInputSettings()

        surfaceView = SurfaceView(this).apply {
            isFocusable = true
            isFocusableInTouchMode = true
            holder.addCallback(this@MainActivity)
            // Bypass Android VSYNC input batching for raw 240Hz S-Pen EMR samples
            requestUnbufferedDispatch(InputDevice.SOURCE_STYLUS)
            requestUnbufferedDispatch(InputDevice.SOURCE_TOUCHSCREEN)
            // Controller sticks too: each sample goes out as it arrives, not once per frame.
            requestUnbufferedDispatch(InputDevice.SOURCE_JOYSTICK)
            requestUnbufferedDispatch(InputDevice.SOURCE_MOUSE)
            // Captured mice deliver their deltas as SOURCE_MOUSE_RELATIVE (a different class):
            // without this they're batched to the display's vsync (up to a frame of delay).
            requestUnbufferedDispatch(InputDevice.SOURCE_MOUSE_RELATIVE)
            requestUnbufferedDispatch(InputDevice.SOURCE_TOUCHPAD)
            setOnTouchListener { v, ev -> routeMotion(v, ev) }
            setOnHoverListener { v, ev -> routeMotion(v, ev) }
            setOnGenericMotionListener { _, ev ->
                if (isPointerDevice(ev)) routeUncapturedMouse() else false
            }
            setOnCapturedPointerListener { _, ev ->
                if (forwardKbdMouse) inputForwarder.onMouse(ev) else false
            }
        }

        keyCaptureView = KeyCaptureView(this)
        keyboardButton = TextView(this).apply {
            text = "⌨"
            textSize = 20f
            setTextColor(UiTheme.TEXT_PRIMARY)
            gravity = Gravity.CENTER
            background = UiTheme.rippleBox(this@MainActivity, UiTheme.SURFACE_GLASS, 14f, UiTheme.BORDER_STRONG)
            elevation = UiTheme.dpf(this@MainActivity, 8f)
            contentDescription = "Toggle on-screen keyboard"
            setOnClickListener { toggleSoftKeyboard() }
        }

        statusDot = UiTheme.statusDot(this, UiTheme.STATUS_WARN, sizeDp = 8f)
        statusText = TextView(this).apply {
            textSize = 12.5f
            typeface = UiTheme.FONT_MEDIUM
            setTextColor(UiTheme.TEXT_PRIMARY)
            maxLines = 1
            ellipsize = android.text.TextUtils.TruncateAt.END
        }
        val settingsGear = TextView(this).apply {
            text = "⚙"
            textSize = 15f
            setTextColor(UiTheme.TEXT_PRIMARY)
            gravity = Gravity.CENTER
            background = UiTheme.rippleBox(this@MainActivity, UiTheme.ACCENT_SOFT, 999f, UiTheme.BORDER_SUBTLE)
            setPadding(UiTheme.dp(this@MainActivity, 10f), UiTheme.dp(this@MainActivity, 4f), UiTheme.dp(this@MainActivity, 10f), UiTheme.dp(this@MainActivity, 4f))
            contentDescription = "Open SlateLink settings"
            setOnClickListener { showSettingsDialog() }
        }
        statusPill = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            background = UiTheme.roundedBox(this@MainActivity, UiTheme.SURFACE_GLASS, 999f, UiTheme.BORDER_STRONG, 1f)
            elevation = UiTheme.dpf(this@MainActivity, 8f)
            setPadding(
                UiTheme.dp(this@MainActivity, 14f),
                UiTheme.dp(this@MainActivity, 6f),
                UiTheme.dp(this@MainActivity, 6f),
                UiTheme.dp(this@MainActivity, 6f),
            )
            addView(statusDot, (statusDot.layoutParams as LinearLayout.LayoutParams).apply {
                marginEnd = UiTheme.dp(this@MainActivity, 8f)
            })
            addView(statusText, LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.WRAP_CONTENT, LinearLayout.LayoutParams.WRAP_CONTENT
            ).apply { marginEnd = UiTheme.dp(this@MainActivity, 10f) })
            addView(settingsGear)
            setOnClickListener { revealControls() }
            setOnLongClickListener {
                showSettingsDialog()
                true
            }
        }

        unlockPanel = buildUnlockPanel()
        keyBar = buildKeyBar()
        stateCard = buildStateCard()

        revealHandle = FrameLayout(this).apply {
            // Sleek 4x56 dp rounded pill inside a generous 24x76 dp touch target.
            addView(
                View(this@MainActivity).apply {
                    background = UiTheme.roundedBox(this@MainActivity, 0x66F8FAFC, 999f, 0x33FFFFFF, 0.75f)
                },
                FrameLayout.LayoutParams(UiTheme.dp(this@MainActivity, 4f), UiTheme.dp(this@MainActivity, 56f), Gravity.START or Gravity.CENTER_VERTICAL).apply {
                    marginStart = UiTheme.dp(this@MainActivity, 4f)
                }
            )
            contentDescription = "Show SlateLink controls"
            setOnClickListener { revealControls() }
        }

        inputGrid = InputGridView(this).apply { visibility = View.GONE }
        val cardWidth = (resources.displayMetrics.widthPixels - UiTheme.dp(this, 48f))
            .coerceIn(UiTheme.dp(this, 280f), UiTheme.dp(this, 480f))
        val unlockWidth = (resources.displayMetrics.widthPixels - UiTheme.dp(this, 48f))
            .coerceIn(UiTheme.dp(this, 280f), UiTheme.dp(this, 440f))
        rootLayout = FrameLayout(this).apply {
            setBackgroundColor(Color.BLACK)
            addView(
                surfaceView,
                FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.MATCH_PARENT,
                    FrameLayout.LayoutParams.MATCH_PARENT,
                    Gravity.CENTER
                )
            )
            addView(
                inputGrid,
                FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT)
            )
            addView(keyCaptureView, FrameLayout.LayoutParams(1, 1))
            addView(
                keyboardButton,
                FrameLayout.LayoutParams(
                    UiTheme.dp(this@MainActivity, 48f),
                    UiTheme.dp(this@MainActivity, 48f),
                    Gravity.BOTTOM or Gravity.END
                ).apply {
                    bottomMargin = UiTheme.dp(this@MainActivity, 16f)
                    marginEnd = UiTheme.dp(this@MainActivity, 16f)
                }
            )
            addView(
                keyBar,
                FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.WRAP_CONTENT, Gravity.BOTTOM
                )
            )
            addView(
                stateCard,
                FrameLayout.LayoutParams(
                    cardWidth, FrameLayout.LayoutParams.WRAP_CONTENT, Gravity.CENTER
                )
            )
            addView(
                unlockPanel,
                FrameLayout.LayoutParams(
                    unlockWidth, FrameLayout.LayoutParams.WRAP_CONTENT, Gravity.CENTER
                )
            )
            addView(
                revealHandle,
                FrameLayout.LayoutParams(
                    UiTheme.dp(this@MainActivity, 24f),
                    UiTheme.dp(this@MainActivity, 76f),
                    Gravity.START or Gravity.CENTER_VERTICAL
                )
            )
            addView(
                statusPill,
                FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    Gravity.TOP or Gravity.END
                ).apply {
                    topMargin = UiTheme.dp(this@MainActivity, 16f)
                    marginEnd = UiTheme.dp(this@MainActivity, 16f)
                }
            )
            addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ ->
                updateSurfaceAspectLayout()
                excludeEdgeGestures()
            }
        }
        // While streaming, the overlay controls are hidden so every touch reaches the PC (they
        // used to sit on the PC's own buttons: GNOME's system menu, game UI). They come back for
        // a few seconds with the left-edge handle, Back, or when Android shows its system bars.
        ViewCompat.setOnApplyWindowInsetsListener(rootLayout) { _, insets ->
            if (insets.isVisible(WindowInsetsCompat.Type.systemBars())) revealControls()
            val cutout = insets.getInsets(WindowInsetsCompat.Type.displayCutout())
            val pad = UiTheme.dp(this, 16f)
            (statusPill.layoutParams as FrameLayout.LayoutParams).apply {
                topMargin = pad + cutout.top
                marginEnd = pad + cutout.right
            }
            (keyboardButton.layoutParams as FrameLayout.LayoutParams).apply {
                bottomMargin = pad + cutout.bottom
                marginEnd = pad + cutout.right
            }
            statusPill.requestLayout()
            keyboardButton.requestLayout()
            // The key bar sits right above the on-screen keyboard. A floating (or split) keyboard
            // leaves only the system's keyboard strip at the bottom (voice / switch-keyboard
            // buttons): the bar then stays docked at the bottom and fills that strip, instead of
            // hovering above it with the picture showing through underneath.
            val ime = insets.getInsets(WindowInsetsCompat.Type.ime()).bottom
            val nav = if (insets.isVisible(WindowInsetsCompat.Type.navigationBars()))
                insets.getInsets(WindowInsetsCompat.Type.navigationBars()).bottom else 0
            val floatingKeyboard = ime < (rootLayout.height.takeIf { it > 0 } ?: resources.displayMetrics.heightPixels) / 5
            val strip = if (floatingKeyboard) maxOf(ime, nav) else 0
            keyBar.translationY = if (floatingKeyboard) 0f else -ime.toFloat()
            if (keyBar.paddingBottom != strip) keyBar.setPadding(0, 0, 0, strip)
            insets
        }
        setContentView(rootLayout)
        // Files dragged onto SlateLink from another app (split screen / pop-up view) go to the PC.
        rootLayout.setOnDragListener { _, ev ->
            if (ev.action == DragEvent.ACTION_DROP) onDropped(ev)
            true
        }
        updateInputGrid()

        session.apply(settings)
        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                // Edge swipes happen by accident while drawing: closing (which also stops the
                // PC side) needs a second back within 2 s.
                val now = SystemClock.uptimeMillis()
                if (now - lastBackMs < 2_000) {
                    unpin()
                    finish()
                } else {
                    lastBackMs = now
                    revealControls()
                    Toast.makeText(
                        this@MainActivity,
                        if (settings.pcAuto) "Back again to close SlateLink (stops the PC side too)" else "Back again to close SlateLink",
                        Toast.LENGTH_SHORT
                    ).show()
                }
            }
        })
        getSystemService(InputManager::class.java)
            .registerInputDeviceListener(deviceListener, Handler(Looper.getMainLooper()))
    }

    /** Settings that only affect how input is produced (no reconnect needed). */
    private fun applyInputSettings() {
        inputForwarder.redundantStateChanges = !settings.useUsb // UDP: send state changes twice
        inputForwarder.touchpadMode = settings.touchpadMode
        gamepadForwarder.redundantStateChanges = !settings.useUsb
        sPenBridge.redundantEdges = !settings.useUsb
    }

    // ------------------------------------------------------------------ input routing

    private fun hasStylus(ev: MotionEvent): Boolean = (0 until ev.pointerCount).any {
        val t = ev.getToolType(it)
        t == MotionEvent.TOOL_TYPE_STYLUS || t == MotionEvent.TOOL_TYPE_ERASER
    }

    private var touchesSuppressedForPen = false

    private fun routeMotion(v: View, ev: MotionEvent): Boolean {
        if (ev.actionMasked == MotionEvent.ACTION_CANCEL) {
            // Android took this touch/pen stream away (a system gesture): log it so leaks show up.
            Log.i("SlateLinkGestures", "Input stolen by Android: ${if (hasStylus(ev)) "pen" else "touch"} " +
                "x=${ev.x.toInt()} y=${ev.y.toInt()} pointers=${ev.pointerCount}")
        }
        if (isPointerDevice(ev)) return routeUncapturedMouse()
        if (hasStylus(ev)) {
            if (!touchesSuppressedForPen) {
                inputForwarder.cancelTouches() // palm that landed just before the pen
                touchesSuppressedForPen = true
            }
            return sPenBridge.handleMotionEvent(ev, v.width.toFloat(), v.height.toFloat())
        }
        // A finger hovering (Samsung air view) is not a touch.
        when (ev.actionMasked) {
            MotionEvent.ACTION_HOVER_ENTER, MotionEvent.ACTION_HOVER_MOVE, MotionEvent.ACTION_HOVER_EXIT -> return true
        }
        if (!touchEnabled) return true
        val penRecentlyNear = sPenBridge.isPenNear() ||
            SystemClock.uptimeMillis() - sPenBridge.lastPenEventUptimeMs < PALM_GRACE_MS
        if (palmRejection && penRecentlyNear) {
            // A palm landing while the pen is near: ignore its whole gesture, not just the part
            // inside the grace window (after it, the resting palm would start touching).
            if (ev.actionMasked == MotionEvent.ACTION_DOWN) touchesSuppressedForPen = true
            return true
        }
        if (ev.actionMasked == MotionEvent.ACTION_DOWN) touchesSuppressedForPen = false
        if (touchesSuppressedForPen) return true // finish ignoring the palm gesture
        inputForwarder.onTouch(ev, v.width.toFloat(), v.height.toFloat())
        return true
    }

    private fun isPointerDevice(ev: MotionEvent): Boolean =
        ev.isFromSource(InputDevice.SOURCE_MOUSE) || ev.isFromSource(InputDevice.SOURCE_TOUCHPAD)

    /**
     * A mouse/touchpad event that arrived WITHOUT pointer capture. Never forward it: Android is
     * drawing its own pointer for it, so forwarding would move two cursors at once (the flicker).
     * Instead grab the mouse right away; from then on events arrive via the captured listener
     * and Android hides its pointer. With capture switched off (Ctrl+Alt+Shift+Z) the mouse
     * simply works on the tablet itself.
     */
    private fun routeUncapturedMouse(): Boolean {
        if (!forwardKbdMouse || !mouseCaptureWanted) return false
        requestCaptureNow()
        return true
    }

    private var lastCaptureRequestMs = 0L

    /** The focused view must own pointer capture (focus moving away releases it). */
    private fun captureTarget(): View = if (softKeyboardActive) keyCaptureView else surfaceView

    private fun requestCaptureNow() {
        val now = SystemClock.uptimeMillis()
        if (now - lastCaptureRequestMs < 250) return
        lastCaptureRequestMs = now
        val target = captureTarget()
        if (target.hasPointerCapture() || !hasWindowFocus()) return
        if (!target.hasFocus()) target.requestFocus()
        target.requestPointerCapture()
        Log.i("SlateLinkInput", "Requested pointer capture on ${target.javaClass.simpleName}")
        // Focus can settle a frame later (e.g. right after a dialog closes): check once more.
        target.postDelayed({
            if (!target.hasPointerCapture() && hasWindowFocus() && mouseCaptureWanted && forwardKbdMouse) {
                if (!target.hasFocus()) target.requestFocus()
                target.requestPointerCapture()
            }
        }, 300)
    }

    private fun isExternalKeyboard(ev: KeyEvent): Boolean {
        val dev = ev.device ?: return false
        // No isExternal check: Samsung's pogo-pin Book Cover keyboard and some Bluetooth
        // keyboards aren't flagged external. Built-in buttons are excluded as non-alphabetic.
        return !dev.isVirtual &&
            (dev.sources and InputDevice.SOURCE_KEYBOARD) == InputDevice.SOURCE_KEYBOARD &&
            dev.keyboardType == InputDevice.KEYBOARD_TYPE_ALPHABETIC
    }

    /** Controller sticks / triggers / hat: forwarded before any view sees them. */
    override fun dispatchGenericMotionEvent(ev: MotionEvent): Boolean {
        if (settings.gamepad && gamepadForwarder.onMotion(ev)) {
            updateStatusPillSoon()
            return true
        }
        return super.dispatchGenericMotionEvent(ev)
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        // Controller buttons first (so e.g. B never acts as Back on the tablet).
        if (settings.gamepad && gamepadForwarder.onKey(event)) {
            updateStatusPillSoon()
            return true
        }
        if (forwardKbdMouse) {
            if (isExternalKeyboard(event)) {
                // Ctrl+Alt+Shift+Z toggles mouse capture (like Moonlight) instead of forwarding.
                if (event.keyCode == KeyEvent.KEYCODE_Z && event.isCtrlPressed && event.isAltPressed &&
                    event.isShiftPressed
                ) {
                    if (event.action == KeyEvent.ACTION_DOWN && event.repeatCount == 0) toggleMouseCapture()
                    return true
                }
                if (inputForwarder.onKey(event)) return true
            } else if (softKeyboardActive && event.deviceId == KeyCharacterMapVirtual &&
                event.keyCode != KeyEvent.KEYCODE_BACK
            ) {
                // On-screen keyboard keys: tap on each press (its own repeat included).
                // Modifiers are applied from each key's meta state; skip the IME's separate
                // Shift/Ctrl/Alt events so they don't arrive as stray lone taps.
                if (event.action == KeyEvent.ACTION_DOWN && !KeyEvent.isModifierKey(event.keyCode)) {
                    val code = KeyMaps.androidToLinux(event.keyCode)
                    if (code > 0) {
                        val mods = buildList {
                            addAll(takeStickyMods())
                            if (event.isCtrlPressed) add(29)
                            if (event.isAltPressed) add(56)
                            if (event.isShiftPressed) add(KeyMaps.KEY_LEFTSHIFT)
                        }
                        inputForwarder.tapCombo(mods, code)
                    }
                }
                return true
            }
        }
        return super.dispatchKeyEvent(event)
    }

    // ------------------------------------------------------------------ mouse capture

    private val deviceListener = object : InputManager.InputDeviceListener {
        override fun onInputDeviceAdded(deviceId: Int) = updateMouseCapture()
        override fun onInputDeviceRemoved(deviceId: Int) {
            gamepadForwarder.onDeviceRemoved(deviceId)
            updateStatusPillSoon()
            updateMouseCapture()
        }
        override fun onInputDeviceChanged(deviceId: Int) = updateMouseCapture()
    }

    private var mouseCaptureWanted = true

    /** Any real (non-virtual) mouse or touchpad, wherever it's attached (USB, BT, pogo pins).
     *  The built-in touchscreen and S-Pen report touchscreen/stylus sources, not these. */
    private fun pointerDeviceConnected(): Boolean = InputDevice.getDeviceIds().any { id ->
        val d = InputDevice.getDevice(id) ?: return@any false
        !d.isVirtual &&
            (d.supportsSource(InputDevice.SOURCE_MOUSE) || d.supportsSource(InputDevice.SOURCE_TOUCHPAD))
    }

    /** Official Android path for raw mouse input: pointer capture on the focused view. */
    private fun updateMouseCapture() {
        val want = forwardKbdMouse && mouseCaptureWanted && hasWindowFocus() && pointerDeviceConnected()
        val target = captureTarget()
        if (want && !target.hasPointerCapture()) {
            requestCaptureNow()
        } else if (!want && target.hasPointerCapture()) {
            target.releasePointerCapture()
        }
        surfaceView.postDelayed({ updateStatusPill() }, 150)
    }

    private fun toggleMouseCapture() {
        mouseCaptureWanted = !mouseCaptureWanted
        if (!mouseCaptureWanted) inputForwarder.releaseMouseButtons()
        updateMouseCapture()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus) {
            inputForwarder.releaseAll()
            gamepadForwarder.releaseAll()
        } else {
            enterImmersiveMode()
            setSystemKeyCapture(forwardKbdMouse)
            pin()
            session.onWindowFocused()
        }
        updateMouseCapture()
    }

    // ------------------------------------------------------------------ system key capture

    private var systemKeyCaptureState: Boolean? = null

    /**
     * Let the Meta/Super ("Windows") key and other system shortcuts reach the PC instead of
     * Android (e.g. Meta -> Android Home). Two official routes, used via reflection so the app
     * still builds against SDK 36 and runs on firmware without them:
     *  1. Android 16 QPR2+: WindowManager.LayoutParams.setKeyboardCaptureEnabled(true) with the
     *     CAPTURE_KEYBOARD permission. Home/Overview/Power stay with the system; long-press Esc
     *     exits capture.
     *  2. Samsung One UI (DeX remote-desktop API): SemWindowManager.requestMetaKeyEvent().
     */
    private fun setSystemKeyCapture(enable: Boolean) {
        if (systemKeyCaptureState == enable) return
        systemKeyCaptureState = enable
        val routes = mutableListOf<String>()
        runCatching {
            val lp = window.attributes
            val m = lp.javaClass.getMethod("setKeyboardCaptureEnabled", Boolean::class.javaPrimitiveType)
            m.invoke(lp, enable)
            window.attributes = lp
            routes += "Android keyboard capture"
        }.onFailure { Log.i("SlateLinkInput", "Android keyboard capture API unavailable: ${it.javaClass.simpleName}") }
        runCatching {
            val cls = Class.forName("com.samsung.android.view.SemWindowManager")
            val inst = cls.getMethod("getInstance").invoke(null)
            cls.getMethod("requestMetaKeyEvent", android.content.ComponentName::class.java, Boolean::class.javaPrimitiveType)
                .invoke(inst, componentName, enable)
            routes += "Samsung Meta-key request"
        }.onFailure { Log.i("SlateLinkInput", "Samsung Meta-key API unavailable: ${it.javaClass.simpleName}") }
        Log.i("SlateLinkInput", "System key capture ${if (enable) "ON" else "OFF"} via: ${routes.ifEmpty { listOf("none") }}")
    }

    // ------------------------------------------------------------------ on-screen keyboard

    /** The armed sticky modifiers, cleared (they apply to one key). */
    private fun takeStickyMods(): List<Int> {
        if (stickyMods.isEmpty()) return emptyList()
        val mods = stickyMods.toList()
        stickyMods.clear()
        runOnUiThread { refreshModButtons() }
        return mods
    }

    private fun refreshModButtons() {
        for ((code, button) in modButtons) {
            val active = code in stickyMods
            button.background = UiTheme.rippleBox(
                this,
                fill = if (active) UiTheme.ACCENT else UiTheme.SURFACE_KEY,
                radiusDp = 8f,
                strokeColor = if (active) UiTheme.ACCENT_BORDER else UiTheme.BORDER_SUBTLE,
            )
            button.setTextColor(UiTheme.TEXT_PRIMARY)
        }
    }

    private fun buildKeyBar(): android.widget.HorizontalScrollView {
        val row = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(UiTheme.dp(this@MainActivity, 8f), UiTheme.dp(this@MainActivity, 7f), UiTheme.dp(this@MainActivity, 8f), UiTheme.dp(this@MainActivity, 7f))
        }
        fun groupDivider() {
            row.addView(
                View(this).apply { setBackgroundColor(UiTheme.BORDER_SUBTLE) },
                LinearLayout.LayoutParams(UiTheme.dp(this, 1f).coerceAtLeast(1), UiTheme.dp(this, 22f)).apply {
                    marginStart = UiTheme.dp(this@MainActivity, 4f)
                    marginEnd = UiTheme.dp(this@MainActivity, 8f)
                }
            )
        }
        fun action(label: String, onClick: () -> Unit) {
            row.addView(TextView(this).apply {
                text = label
                textSize = 13.5f
                typeface = UiTheme.FONT_MEDIUM
                setTextColor(UiTheme.TEXT_PRIMARY)
                background = UiTheme.rippleBox(this@MainActivity, UiTheme.SURFACE_KEY_ALT, 8f, UiTheme.BORDER_SUBTLE)
                gravity = Gravity.CENTER
                minWidth = UiTheme.dp(this@MainActivity, 46f)
                setPadding(UiTheme.dp(this@MainActivity, 12f), UiTheme.dp(this@MainActivity, 9f), UiTheme.dp(this@MainActivity, 12f), UiTheme.dp(this@MainActivity, 9f))
                setOnClickListener { onClick() }
            }, LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.WRAP_CONTENT, LinearLayout.LayoutParams.WRAP_CONTENT
            ).apply { marginEnd = UiTheme.dp(this@MainActivity, 5f) })
        }
        /** [tapSends]: a tap sends the key itself (with any armed modifiers) and a long press
         *  arms it, for keys that are useful alone (Super opens GNOME's Activities). */
        fun key(label: String, code: Int, modifier: Boolean = false, tapSends: Boolean = false) {
            fun toggleSticky() {
                if (!stickyMods.remove(code)) stickyMods.add(code)
                refreshModButtons()
            }
            val b = TextView(this).apply {
                text = label
                textSize = 13.5f
                typeface = UiTheme.FONT_MEDIUM
                setTextColor(UiTheme.TEXT_PRIMARY)
                background = UiTheme.rippleBox(this@MainActivity, UiTheme.SURFACE_KEY, 8f, UiTheme.BORDER_SUBTLE)
                gravity = Gravity.CENTER
                minWidth = UiTheme.dp(this@MainActivity, 46f)
                setPadding(UiTheme.dp(this@MainActivity, 12f), UiTheme.dp(this@MainActivity, 9f), UiTheme.dp(this@MainActivity, 12f), UiTheme.dp(this@MainActivity, 9f))
                setOnClickListener {
                    if (modifier && (!tapSends || code in stickyMods)) {
                        toggleSticky() // arm, or disarm an armed one
                    } else {
                        inputForwarder.tapCombo(takeStickyMods(), code)
                    }
                }
                if (modifier && tapSends) {
                    setOnLongClickListener { toggleSticky(); true }
                }
            }
            if (modifier) modButtons[code] = b
            row.addView(b, LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.WRAP_CONTENT, LinearLayout.LayoutParams.WRAP_CONTENT
            ).apply { marginEnd = UiTheme.dp(this@MainActivity, 5f) })
        }
        // Most-used controls and modifiers first so they're reachable without scrolling.
        action("✕") { if (softKeyboardActive) toggleSoftKeyboard() } // close bar + keyboard
        action("abc") { // Android's keyboard back (the bar stays)
            keyCaptureView.requestFocus()
            getSystemService(InputMethodManager::class.java)
                .showSoftInput(keyCaptureView, InputMethodManager.SHOW_IMPLICIT)
        }
        groupDivider()
        key("Esc", 1)
        key("Tab", 15)
        key("Ctrl", 29, modifier = true)
        key("Alt", 56, modifier = true)
        key("Super", 125, modifier = true, tapSends = true) // tap: Activities; long press: Super+…
        key("Shift", KeyMaps.KEY_LEFTSHIFT, modifier = true)
        groupDivider()
        key("←", 105); key("↑", 103); key("↓", 108); key("→", 106)
        key("Del", 111)
        key("Home", 102); key("End", 107); key("PgUp", 104); key("PgDn", 109)
        key("Ins", 110); key("PrtSc", 99)
        groupDivider()
        intArrayOf(59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 87, 88) // F1..F12
            .forEachIndexed { i, code -> key("F${i + 1}", code) }
        val dock = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            addView(UiTheme.divider(this@MainActivity))
            addView(row)
        }
        return android.widget.HorizontalScrollView(this).apply {
            setBackgroundColor(UiTheme.SURFACE_KEYBAR)
            isHorizontalScrollBarEnabled = false
            visibility = View.GONE
            addView(dock)
        }
    }

    private fun toggleSoftKeyboard() {
        val imm = getSystemService(InputMethodManager::class.java)
        softKeyboardActive = !softKeyboardActive
        lastCaptureRequestMs = 0L
        surfaceView.post { updateMouseCapture() } // capture follows the newly focused view
        if (softKeyboardActive) {
            keyCaptureView.requestFocus()
            imm.showSoftInput(keyCaptureView, InputMethodManager.SHOW_IMPLICIT)
            keyboardButton.background = UiTheme.rippleBox(this, UiTheme.ACCENT, 14f, UiTheme.ACCENT_BORDER)
        } else {
            imm.hideSoftInputFromWindow(keyCaptureView.windowToken, 0)
            keyboardButton.background = UiTheme.rippleBox(this, UiTheme.SURFACE_GLASS, 14f, UiTheme.BORDER_STRONG)
            surfaceView.requestFocus()
        }
        keyBar.visibility = if (softKeyboardActive) View.VISIBLE else View.GONE
        if (!softKeyboardActive && stickyMods.isNotEmpty()) {
            stickyMods.clear()
            refreshModButtons()
        }
        applyOverlayVisibility()
    }

    /** Invisible editor that turns on-screen keyboard input into key presses for the laptop. */
    inner class KeyCaptureView(ctx: Context) : View(ctx) {
        init {
            isFocusable = true
            isFocusableInTouchMode = true
            requestUnbufferedDispatch(InputDevice.SOURCE_JOYSTICK)
            // Captured mouse/touchpad moves arrive here while it has focus: no vsync batching.
            requestUnbufferedDispatch(InputDevice.SOURCE_MOUSE)
            requestUnbufferedDispatch(InputDevice.SOURCE_MOUSE_RELATIVE)
            requestUnbufferedDispatch(InputDevice.SOURCE_TOUCHPAD)
            // Owns pointer capture while the on-screen keyboard is open.
            setOnCapturedPointerListener { _, ev ->
                if (forwardKbdMouse) inputForwarder.onMouse(ev) else false
            }
        }

        override fun onCheckIsTextEditor() = true

        override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
            // Visible-password: no autocorrect/suggestions, characters are committed one by one.
            outAttrs.inputType = InputType.TYPE_CLASS_TEXT or
                InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_FLAG_NO_FULLSCREEN or
                EditorInfo.IME_ACTION_NONE
            // Images too: the keyboard's clipboard panel can paste them (they go to the PC's
            // clipboard, then Ctrl+V there). Without this it offers only text.
            EditorInfoCompat.setContentMimeTypes(outAttrs, PASTE_IMAGE_TYPES)
            val base = object : BaseInputConnection(this, false) {
                override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean {
                    if (text.isNullOrEmpty()) return true
                    val mods = takeStickyMods()
                    val key = if (text.length == 1) KeyMaps.charToKey(text[0]) else null
                    if (mods.isNotEmpty() && key != null) {
                        // Sticky Ctrl/Alt/Super + a typed character: one combo (e.g. Ctrl+C).
                        val (code, shift) = key
                        inputForwarder.tapCombo(if (shift) mods + KeyMaps.KEY_LEFTSHIFT else mods, code)
                    } else {
                        inputForwarder.typeText(text)
                    }
                    return true
                }

                override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
                    val mods = takeStickyMods() // armed Ctrl/Alt/Shift apply (Ctrl+Backspace...)
                    repeat(beforeLength.coerceIn(0, 64)) { inputForwarder.tapCombo(mods, 14) } // Backspace
                    repeat(afterLength.coerceIn(0, 64)) { inputForwarder.tapCombo(mods, 111) } // Delete
                    return true
                }

                override fun performEditorAction(actionCode: Int): Boolean {
                    inputForwarder.tapCombo(takeStickyMods(), 28) // Enter (Shift+Enter...)
                    return true
                }
            }
            return InputConnectionCompat.createWrapper(base, outAttrs) { info, flags, _ ->
                pasteImageFromKeyboard(info, flags)
            }
        }
    }

    /** The keyboard pasted an image: send it to the PC's clipboard, then paste it there. */
    private fun pasteImageFromKeyboard(info: InputContentInfoCompat, flags: Int): Boolean {
        val desc = info.description
        val mime = PASTE_IMAGE_TYPES.firstOrNull { desc.hasMimeType(it) } ?: return false
        if (flags and InputConnectionCompat.INPUT_CONTENT_GRANT_READ_URI_PERMISSION != 0) {
            runCatching { info.requestPermission() }.onFailure { return false }
        }
        Thread({
            val data = runCatching {
                contentResolver.openInputStream(info.contentUri)?.use { input ->
                    val out = java.io.ByteArrayOutputStream()
                    val buf = ByteArray(64 * 1024)
                    while (true) {
                        val n = input.read(buf)
                        if (n < 0) break
                        out.write(buf, 0, n)
                        if (out.size() > 25 * 1024 * 1024) return@use null // (the clipboard limit)
                    }
                    out.toByteArray()
                }
            }.getOrNull()
            runCatching { info.releasePermission() }
            runOnUiThread {
                // Runs once the PC says its clipboard holds the image: then paste it there.
                val result = data?.let { session.pasteImage(mime, it) { inputForwarder.tapCombo(listOf(29), 47) } } // Ctrl+V
                val error = when {
                    data == null -> "Couldn't read the pasted image"
                    result == null -> "Turn on clipboard sharing to paste images on the PC"
                    result == ClipboardSync.PasteResult.TOO_BIG -> "That image is too big to paste (25 MB at most)"
                    result == ClipboardSync.PasteResult.OFFLINE -> "Not connected to the PC's clipboard yet"
                    result == ClipboardSync.PasteResult.BUSY -> "Still sending to the PC, try again in a moment"
                    else -> null
                }
                if (error != null) Toast.makeText(this, error, Toast.LENGTH_SHORT).show()
            }
        }, "SlateLink-PasteImage").start()
        return true
    }

    private fun updateSurfaceAspectLayout() {
        val parentW = rootLayout.width
        val parentH = rootLayout.height
        if (parentW <= 0 || parentH <= 0) return

        val (targetW, targetH) = if (!aspectFit || videoWidth <= 0 || videoHeight <= 0) {
            FrameLayout.LayoutParams.MATCH_PARENT to FrameLayout.LayoutParams.MATCH_PARENT
        } else {
            val streamAspect = videoWidth.toFloat() / videoHeight.toFloat()
            val viewAspect = parentW.toFloat() / parentH.toFloat()
            if (streamAspect > viewAspect) {
                parentW to (parentW / streamAspect).toInt().coerceAtLeast(1)
            } else {
                (parentH * streamAspect).toInt().coerceAtLeast(1) to parentH
            }
        }

        val lp = surfaceView.layoutParams as FrameLayout.LayoutParams
        val wantW = if (targetW < 0) parentW else targetW
        val wantH = if (targetH < 0) parentH else targetH
        val laidOut = surfaceView.width == wantW && surfaceView.height == wantH
        if (lp.width != targetW || lp.height != targetH || lp.gravity != Gravity.CENTER || !laidOut) {
            lp.width = targetW
            lp.height = targetH
            lp.gravity = Gravity.CENTER
            surfaceView.layoutParams = lp // (also requests a new layout pass)
        }
    }

    // ------------------------------------------------------------------ settings

    private fun showSettingsDialog() {
        if (activeSettingsDialog?.isShowing == true) return
        activeSettingsDialog = SettingsDialog.show(
            ctx = this,
            initial = settings,
            currentSettings = { settings },
            status = lastStatus,
            discoveredPcs = session.discoveredPcs(),
            onApply = { new -> applySettings(new) },
            onStopPcAndExit = {
                session.stopPcAndClose()
                unpin()
                finish()
            },
            onDismiss = {
                activeSettingsDialog = null
                enterImmersiveMode()
            },
        )
    }

    private fun applySettings(new: Settings) {
        val old = settings
        // Release anything held by input that is being switched off or rerouted.
        if (old.touchEnabled && !new.touchEnabled) inputForwarder.cancelTouches()
        if (old.forwardInput && !new.forwardInput) inputForwarder.releaseAll()
        if (old.gamepad && !new.gamepad) gamepadForwarder.releaseAll()
        if (old.useUsb != new.useUsb) {
            sPenBridge.releasePen()
            inputForwarder.releaseAll()
        }
        settings = new
        new.save(Settings.prefs(this))
        applyInputSettings()
        setSystemKeyCapture(new.forwardInput)
        updateMouseCapture()
        updateSurfaceAspectLayout()
        if (new.pinApp && !old.pinApp) pinAsked = false
        if (new.pinApp) pin() else unpin()
        if (old.blockGestures != new.blockGestures) applyGestureGuard()
        updateInputGrid()
        session.apply(new)
    }

    /** Input-only mode shows the static grid instead of the (stopped) video. */
    private fun updateInputGrid() {
        val vis = if (settings.pcMode == "pen_only") View.VISIBLE else View.GONE
        if (inputGrid.visibility != vis) inputGrid.visibility = vis
    }

    // ------------------------------------------------------------------ accidental system gestures

    private val pinned: Boolean
        get() = getSystemService(android.app.ActivityManager::class.java).lockTaskModeState !=
            android.app.ActivityManager.LOCK_TASK_MODE_NONE

    /**
     * Android screen pinning (the official way to keep an app on screen): while pinned, the
     * Home / Recents swipe can't send SlateLink to the background in the middle of a stroke.
     * The user leaves with the system's own "swipe up and hold" (or back twice in the app).
     */
    private var pinAsked = false // ask Android once per launch; never nag after a "Cancel"

    private fun pin() {
        if (!settings.pinApp || pinned || pinAsked || !hasWindowFocus()) return
        pinAsked = true
        runCatching { startLockTask() }.onFailure { Log.w("SlateLinkInput", "Screen pinning unavailable: ${it.message}") }
    }

    private fun unpin() {
        if (pinned) runCatching { stopLockTask() }
    }

    /** Ask Android to leave the left/right screen edges to the app (no back-swipe mid-stroke);
     *  the system honours up to 200 dp of each edge. */
    private fun excludeEdgeGestures() {
        val h = rootLayout.height
        val w = rootLayout.width
        if (w <= 0 || h <= 0) return
        val edge = (48 * resources.displayMetrics.density).toInt()
        val rects = (0 until h step (h / 4).coerceAtLeast(1)).flatMap { top ->
            val bottom = (top + h / 4).coerceAtMost(h)
            listOf(android.graphics.Rect(0, top, edge, bottom), android.graphics.Rect(w - edge, top, w, bottom))
        }
        rootLayout.systemGestureExclusionRects = rects
    }

    // ------------------------------------------------------------------ session callbacks

    override fun onStatus(status: SlateLinkSession.Status) {
        val wasLocked = lastStatus.pcLocked
        lastStatus = status
        checkFallback()
        if (!status.pcLocked) unlockDismissed = false
        if (status.pcLocked && !wasLocked) Log.i("SlateLinkInput", "PC screen is locked")
        updateUnlockPanel()
        updateStateCard()
        updateStatusPill()
    }

    private fun buildStateCard(): LinearLayout {
        stateDot = UiTheme.statusDot(this, UiTheme.STATUS_WARN, sizeDp = 10f)
        stateTitle = TextView(this).apply {
            textSize = 18f
            typeface = UiTheme.FONT_MEDIUM
            setTextColor(UiTheme.TEXT_PRIMARY)
            gravity = Gravity.CENTER
        }
        stateSubtitle = TextView(this).apply {
            textSize = 13.5f
            setTextColor(UiTheme.TEXT_SECONDARY)
            gravity = Gravity.CENTER
            setPadding(0, UiTheme.dp(this@MainActivity, 6f), 0, 0)
        }
        val titleRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER
            addView(stateDot, (stateDot.layoutParams as LinearLayout.LayoutParams).apply {
                marginEnd = UiTheme.dp(this@MainActivity, 10f)
            })
            addView(stateTitle)
        }
        val settingsBtn = UiTheme.pillButton(
            this,
            label = "Settings",
            fill = UiTheme.SURFACE_SECTION,
            textColor = UiTheme.TEXT_PRIMARY,
            strokeColor = UiTheme.BORDER_STRONG,
            radiusDp = 10f,
            padHDp = 18f,
            padVDp = 8f,
            textSp = 13.5f,
        ) { showSettingsDialog() }
        wakeButton = UiTheme.pillButton(
            this,
            label = "Wake PC",
            fill = UiTheme.ACCENT,
            strokeColor = UiTheme.ACCENT_BORDER,
            radiusDp = 10f,
            padHDp = 18f,
            padVDp = 8f,
            textSp = 13.5f,
        ) { wakePc() }.apply { visibility = View.GONE }
        val buttons = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER
            addView(wakeButton, LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.WRAP_CONTENT,
                LinearLayout.LayoutParams.WRAP_CONTENT,
            ).apply { marginEnd = UiTheme.dp(this@MainActivity, 10f) })
            addView(settingsBtn)
        }
        return LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER_HORIZONTAL
            background = UiTheme.roundedBox(this@MainActivity, UiTheme.SURFACE_CARD, 20f, UiTheme.BORDER_STRONG, 1f)
            elevation = UiTheme.dpf(this@MainActivity, 12f)
            val p = UiTheme.dp(this@MainActivity, 24f)
            setPadding(p, p, p, UiTheme.dp(this@MainActivity, 20f))
            visibility = View.GONE
            addView(titleRow)
            addView(stateSubtitle)
            addView(
                buttons,
                LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                ).apply { topMargin = UiTheme.dp(this@MainActivity, 16f) }
            )
        }
    }

    /** Why there's no picture, in words: the PC's own reason when it has one. */
    private var lastCardKey = "__INIT__"
    private lateinit var wakeButton: TextView
    private var lastWakeMs = 0L

    /** PCs the Wake button would wake (the chosen PC, or all known ones). */
    private fun wakeTargets() = WakeOnLan.targets(Settings.prefs(this), settings.pcName)

    private fun wakePc() {
        val now = SystemClock.uptimeMillis()
        if (now - lastWakeMs < 2_000) return // one press sends a burst already
        lastWakeMs = now
        val pcs = wakeTargets()
        if (pcs.isEmpty()) return
        WakeOnLan.wake(this, pcs)
        Toast.makeText(this, "Waking ${pcs.joinToString { it.host }}…", Toast.LENGTH_SHORT).show()
    }

    private fun updateStateCard() {
        if (!::stateCard.isInitialized) return
        val st = lastStatus
        val pcText = st.pc.removePrefix("PC: ")
        val state: Triple<String, String, Int>? = when {
            st.pcLocked -> null // the unlock panel explains it
            st.videoConnected -> null
            settings.pcMode == "pen_only" -> null
            st.pc.isEmpty() || pcText == "searching…" ->
                Triple("Looking for PC…", st.link, UiTheme.STATUS_WARN)
            pcText == "running" || pcText == "starting…" ->
                Triple("Connecting to PC…", st.video, UiTheme.STATUS_WARN)
            else ->
                Triple(pcText.replaceFirstChar { it.uppercase() }, st.link, UiTheme.STATUS_ERR)
        }
        val vis = if (state == null) View.GONE else View.VISIBLE
        if (stateCard.visibility != vis) stateCard.visibility = vis
        if (state == null) return
        // The PC isn't answering (asleep or off): offer to wake it, if its card's MAC is known.
        val pcGone = st.pc.isEmpty() || pcText == "searching…" || pcText.startsWith("agent offline")
        val wakeVis = if (pcGone && wakeTargets().isNotEmpty()) View.VISIBLE else View.GONE
        if (wakeButton.visibility != wakeVis) wakeButton.visibility = wakeVis
        val (title, sub, dotColor) = state
        val key = "$title|$sub|$dotColor"
        if (key != lastCardKey) {
            lastCardKey = key
            UiTheme.setDotColor(stateDot, dotColor)
            stateTitle.text = title
            stateSubtitle.text = sub
            stateSubtitle.visibility = if (sub.isEmpty()) View.GONE else View.VISIBLE
        }
    }

    // ------------------------------------------------------------------ PC lock screen

    private lateinit var unlockPassword: EditText

    /**
     * GNOME shows no picture of its lock screen to screen sharing, but it does take keystrokes.
     * The password typed here is sent as key presses to the PC's own lock screen (which checks it)
     * and is never stored. Assumes the PC's current keyboard layout is US/UK-like.
     */
    private fun buildUnlockPanel(): LinearLayout {
        unlockPassword = EditText(this).apply {
            hint = "PC password"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
            textSize = 15f
            setTextColor(UiTheme.TEXT_PRIMARY)
            setHintTextColor(UiTheme.TEXT_MUTED)
            background = UiTheme.roundedBox(this@MainActivity, UiTheme.SURFACE_INPUT, 12f, UiTheme.BORDER_STRONG, 1f)
            setPadding(UiTheme.dp(this@MainActivity, 14f), UiTheme.dp(this@MainActivity, 12f), UiTheme.dp(this@MainActivity, 14f), UiTheme.dp(this@MainActivity, 12f))
            isSingleLine = true
            imeOptions = android.view.inputmethod.EditorInfo.IME_ACTION_DONE or
                android.view.inputmethod.EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
            setOnEditorActionListener { _, _, _ -> sendUnlock(); true }
        }
        val unlockButton = UiTheme.pillButton(
            this,
            label = "Unlock",
            fill = UiTheme.ACCENT,
            strokeColor = UiTheme.ACCENT_BORDER,
            radiusDp = 10f,
            padHDp = 20f,
            padVDp = 10f,
            textSp = 14.5f,
        ) { sendUnlock() }
        val hideButton = UiTheme.pillButton(
            this,
            label = "Hide",
            fill = UiTheme.SURFACE_SECTION,
            textColor = UiTheme.TEXT_SECONDARY,
            strokeColor = UiTheme.BORDER_SUBTLE,
            radiusDp = 10f,
            padHDp = 18f,
            padVDp = 10f,
            textSp = 14.5f,
        ) {
            unlockDismissed = true
            updateUnlockPanel()
        }
        unlockControls = listOf(unlockPassword, unlockButton)
        return LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = UiTheme.roundedBox(this@MainActivity, UiTheme.SURFACE_CARD, 20f, UiTheme.BORDER_STRONG, 1f)
            elevation = UiTheme.dpf(this@MainActivity, 14f)
            val pad = UiTheme.dp(this@MainActivity, 24f)
            setPadding(pad, pad, pad, UiTheme.dp(this@MainActivity, 20f))
            visibility = View.GONE
            addView(TextView(this@MainActivity).apply {
                text = "PC Locked"
                textSize = 19f
                typeface = UiTheme.FONT_MEDIUM
                setTextColor(UiTheme.TEXT_PRIMARY)
            })
            unlockExplain = TextView(this@MainActivity).apply {
                textSize = 13.5f
                setTextColor(UiTheme.TEXT_SECONDARY)
                setTextIsSelectable(true)
                setPadding(0, UiTheme.dp(this@MainActivity, 8f), 0, UiTheme.dp(this@MainActivity, 14f))
            }
            addView(unlockExplain)
            addView(unlockPassword)
            addView(LinearLayout(this@MainActivity).apply {
                orientation = LinearLayout.HORIZONTAL
                setPadding(0, UiTheme.dp(this@MainActivity, 16f), 0, 0)
                addView(unlockButton)
                addView(View(this@MainActivity), LinearLayout.LayoutParams(0, 1, 1f))
                addView(hideButton)
            })
        }
    }

    private lateinit var unlockExplain: TextView
    private lateinit var unlockControls: List<View>

    private fun updateUnlockPanel() {
        if (!::unlockPanel.isInitialized) return
        val show = lastStatus.pcLocked && !unlockDismissed
        val alreadyVisible = unlockPanel.visibility == View.VISIBLE
        if (!show && !alreadyVisible) return
        // No monitor on the PC while locked: typing can't reach GNOME's lock screen. Say so and
        // say what does work, instead of offering a password box that silently does nothing.
        val noScreen = lastStatus.pc == PcControl.LOCKED_NOSCREEN_STATUS
        val pcHost = settings.pcName.ifEmpty { settings.hostIpName }.ifEmpty { "<pc>" }
        val explain = if (noScreen) {
            "GNOME has no screen while locked (the tablet is its only one), so the password can't " +
                "be typed from here. Unlock from another device:\n\n" +
                "ssh $pcHost 'loginctl unlock-session \$(loginctl show-user \"\$USER\" -p Display --value)'\n\n" +
                "With a monitor or HDMI dummy plug connected, you can type the password here."
        } else {
            "Its screen can't be shown while locked. Type your password: it is typed into the PC's " +
                "lock screen, and the picture comes back once unlocked. (The PC's keyboard layout " +
                "must be English: US or UK.)"
        }
        if (unlockExplain.text != explain) unlockExplain.text = explain
        val ctlVis = if (noScreen) View.GONE else View.VISIBLE
        unlockControls.forEach { if (it.visibility != ctlVis) it.visibility = ctlVis }
        if (show == alreadyVisible) return
        unlockPanel.visibility = if (show) View.VISIBLE else View.GONE
        if (!show) {
            unlockPassword.text.clear()
            getSystemService(InputMethodManager::class.java)
                .hideSoftInputFromWindow(unlockPassword.windowToken, 0)
            surfaceView.requestFocus()
        }
    }

    private fun sendUnlock() {
        val password = unlockPassword.text.toString()
        unlockPassword.text.clear()
        if (password.isEmpty()) return
        Thread({
            // Raise GNOME's password prompt (a click on the lock screen), then type + Enter.
            inputForwarder.clickPrimary()
            Thread.sleep(700)
            inputForwarder.typeText(password)
            Thread.sleep(50)
            inputForwarder.tapKey(28) // Enter
        }, "SlateLink-Unlock").start()
        Toast.makeText(this, "Password sent to the PC's lock screen", Toast.LENGTH_SHORT).show()
    }

    override fun onVideoSize(width: Int, height: Int) {
        videoWidth = width
        videoHeight = height
        updateSurfaceAspectLayout()
        // The stream can switch landscape <-> portrait while a layout pass or a rotation is in
        // flight; check again once it has settled so the picture is never left squeezed.
        surfaceView.post { updateSurfaceAspectLayout() }
        surfaceView.postDelayed({ updateSurfaceAspectLayout() }, 300)
    }

    override fun onSettingsChanged(settings: Settings) {
        this.settings = settings
        settings.save(Settings.prefs(this))
    }

    override fun onNeedNearbyPermission() {
        requestPermissions(arrayOf(android.Manifest.permission.NEARBY_WIFI_DEVICES), REQ_NEARBY)
    }

    /** A mic permission dialog is open: asking again would be answered "denied" at once. */
    private var micPermissionPending = false

    override fun onNeedMicPermission() {
        if (micPermissionPending) return
        micPermissionPending = true
        requestPermissions(arrayOf(android.Manifest.permission.RECORD_AUDIO), REQ_MIC)
    }

    override fun onMessage(text: String) {
        Toast.makeText(this, text, Toast.LENGTH_LONG).show()
    }

    @Deprecated("Deprecated in Java")
    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, grantResults: IntArray) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQ_NEARBY) {
            session.nearbyPermissionResult(grantResults.firstOrNull() == android.content.pm.PackageManager.PERMISSION_GRANTED)
        }
        if (requestCode == REQ_MIC) {
            micPermissionPending = false
            // Empty results: the request was cancelled (not a "no" from the user).
            if (grantResults.isEmpty()) return
            session.micPermissionResult(grantResults[0] == android.content.pm.PackageManager.PERMISSION_GRANTED)
        }
    }

    private var pillPadCount = 0

    /** Refresh the pill when a controller is first seen (cheap: only on a count change). */
    private fun updateStatusPillSoon() {
        val n = gamepadForwarder.connectedCount
        if (n != pillPadCount) {
            pillPadCount = n
            updateStatusPill()
        }
    }

    private val uiHandler = Handler(Looper.getMainLooper())
    private var controlsRevealed = false
    private val hideControls = Runnable {
        controlsRevealed = false
        applyOverlayVisibility()
    }

    private fun revealControls() {
        controlsRevealed = true
        applyOverlayVisibility()
        uiHandler.removeCallbacks(hideControls)
        uiHandler.postDelayed(hideControls, 5_000)
    }

    private var lastPillText = ""
    private var lastPillDotColor = 0

    private fun fadeOverlay(view: View, show: Boolean, targetAlpha: Float) {
        view.animate().cancel()
        view.tag = show // what this view should end up as (another view may stay shown)
        if (show) {
            if (view.visibility != View.VISIBLE) {
                view.alpha = 0f
                view.visibility = View.VISIBLE
            }
            if (view.alpha != targetAlpha) {
                view.animate().alpha(targetAlpha).setDuration(180L).start()
            }
        } else if (view.visibility == View.VISIBLE) {
            view.animate().alpha(0f).setDuration(180L).withEndAction {
                if (view.tag == false) view.visibility = View.GONE
            }.start()
        }
    }

    /** Shown while not streaming (status + settings must stay reachable), when revealed by an
     *  edge swipe, or while the on-screen keyboard is open (its button closes it). */
    private fun applyOverlayVisibility() {
        if (!::statusPill.isInitialized) return
        val st = lastStatus
        // Input-only mode has no video by design: connected input alone counts as "in session".
        val streaming = (st.videoConnected || settings.pcMode == "pen_only") && st.inputConnected
        val show = !streaming || controlsRevealed || softKeyboardActive
        overlayVisibleTarget = show
        val pillAlpha = if (streaming && !controlsRevealed) 0.78f else 0.96f
        val kbdAlpha = if (softKeyboardActive) 1f else if (streaming && !controlsRevealed) 0.75f else 0.94f
        if (show) syncStatusPillContent()
        fadeOverlay(statusPill, show, pillAlpha)
        // While the key bar is up it has its own ✕ (the button would cover its last keys).
        fadeOverlay(keyboardButton, show && !softKeyboardActive, kbdAlpha)
    }

    private fun updateStatusPill() {
        if (!::statusPill.isInitialized) return
        applyOverlayVisibility()
    }

    private fun syncStatusPillContent() {
        val st = lastStatus
        val streaming = (st.videoConnected || settings.pcMode == "pen_only") && st.inputConnected
        val dotColor = when {
            st.pcLocked -> UiTheme.STATUS_ERR
            streaming -> UiTheme.STATUS_OK
            else -> UiTheme.STATUS_WARN
        }
        if (dotColor != lastPillDotColor) {
            lastPillDotColor = dotColor
            UiTheme.setDotColor(statusDot, dotColor)
        }
        val parts = mutableListOf<String>()
        if (st.link.isNotEmpty()) parts += st.link
        if (settings.pcAuto && st.pc.isNotEmpty()) {
            val pc = st.pc.removePrefix("PC: ")
            if (pc.isNotEmpty()) parts += pc
        }
        if (settings.gameMode) parts += "Game"
        parts += when {
            settings.pcMode == "pen_only" -> if (st.inputConnected) "Input Only" else "Input waiting"
            streaming -> "Live"
            else -> st.video.removePrefix("Video: ").ifEmpty { "Connecting" }
        }
        val captured = surfaceView.hasPointerCapture() || keyCaptureView.hasPointerCapture()
        if (captured) parts += "Mouse→PC"
        val pads = gamepadForwarder.connectedCount
        if (settings.gamepad && pads > 0) parts += "🎮 $pads"
        val text = parts.joinToString("  ·  ")
        if (text != lastPillText) {
            lastPillText = text
            statusText.text = text
        }
    }

    // ------------------------------------------------------------------ window / lifecycle

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        request120HzDisplayMode()
    }

    private fun request120HzDisplayMode() {
        val modes = display?.supportedModes ?: return
        val best = modes.maxByOrNull { it.refreshRate } ?: return
        window.attributes = window.attributes.apply { preferredDisplayModeId = best.modeId }
    }

    private fun enterImmersiveMode() {
        WindowCompat.setDecorFitsSystemWindows(window, false)
        WindowInsetsControllerCompat(window, window.decorView).apply {
            hide(WindowInsetsCompat.Type.systemBars())
            systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        }
    }

    override fun surfaceCreated(holder: SurfaceHolder) = session.attachSurface(holder)

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        // Surface ended up a different shape than the stream needs (e.g. after rotating): fix it.
        surfaceView.post { updateSurfaceAspectLayout() }
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        sPenBridge.releasePen()
        session.detachSurface()
    }

    override fun onPointerCaptureChanged(hasCapture: Boolean) {
        super.onPointerCaptureChanged(hasCapture)
        Log.i("SlateLinkInput", "Pointer capture ${if (hasCapture) "acquired" else "released"}")
        if (!hasCapture) inputForwarder.releaseMouseButtons()
        updateStatusPill()
    }

    private val fallback = Runnable {
        if (!isFinishing && !isDestroyed &&
            (lastStatus.pcLocked || (settings.pcMode != "pen_only" && !lastStatus.videoConnected))) {
            inputForwarder.releaseAll()
            gamepadForwarder.releaseAll()
            sPenBridge.releasePen()
            session.close()
            unpin()
            setResult(RESULT_FIRST_USER)
            finish()
        }
    }
    private var waitingForVideo = false
    private fun checkFallback() {
        if (!intent.getBooleanExtra("allowFallback", false)) return
        val unavailable = lastStatus.pcLocked || !lastStatus.videoConnected
        if (!unavailable) {
            uiHandler.removeCallbacks(fallback)
            waitingForVideo = false
        }
        if (lastStatus.pcLocked) uiHandler.removeCallbacks(fallback)
        if (unavailable && (!waitingForVideo || lastStatus.pcLocked) && lifecycle.currentState.isAtLeast(
                androidx.lifecycle.Lifecycle.State.STARTED)) {
            waitingForVideo = true
            uiHandler.postDelayed(fallback, if (lastStatus.pcLocked) 0L else 10000L)
        }
    }

    override fun onStart() {
        super.onStart()
        session.onForeground()
    }

    override fun onResume() {
        super.onResume()
        checkFallback()
        applyGestureGuard()
    }

    /** Block the gestures that steal touches while SlateLink is in front (see GestureGuard). */
    private fun applyGestureGuard() {
        val prefs = Settings.prefs(this)
        if (!settings.blockGestures) {
            GestureGuard.release(this, prefs)
        } else if (!GestureGuard.engage(this, prefs) && !gestureHintShown) {
            gestureHintShown = true
            Log.i("SlateLinkGestures", "WRITE_SECURE_SETTINGS not granted; Android gestures stay active")
            onMessage("To stop Android gestures from stealing touches, run once on a PC: " +
                "adb shell pm grant $packageName android.permission.WRITE_SECURE_SETTINGS")
        }
    }

    private var gestureHintShown = false

    override fun onPause() {
        GestureGuard.release(this, Settings.prefs(this)) // the user's gestures back the moment we leave
        // A lost Activity does not always produce ACTION_UP/HOVER_EXIT. Release the remote
        // uinput stylus immediately so it cannot retain pointer capture in an Electron canvas.
        sPenBridge.releasePen()
        inputForwarder.releaseAll()
        gamepadForwarder.releaseAll()
        super.onPause()
    }

    override fun onStop() {
        uiHandler.removeCallbacks(fallback)
        waitingForVideo = false
        session.onBackground()
        super.onStop()
    }

    override fun onDestroy() {
        uiHandler.removeCallbacks(hideControls)
        activeSettingsDialog?.dismiss()
        activeSettingsDialog = null
        // Closing the session drops the control link: the PC ends the session it started for us.
        session.close()
        sPenBridge.close()
        inputForwarder.close()
        gamepadForwarder.close()
        runCatching { getSystemService(InputManager::class.java).unregisterInputDeviceListener(deviceListener) }
        super.onDestroy()
    }

    private companion object {
        const val REQ_NEARBY = 41
        const val REQ_MIC = 42
        /** What the PC agent accepts as a clipboard image. */
        val PASTE_IMAGE_TYPES = arrayOf("image/png", "image/jpeg", "image/webp", "image/gif", "image/bmp")
    }
}
