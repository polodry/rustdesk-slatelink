package dev.slatelink.s9

import android.content.Context
import android.net.wifi.WifiManager
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import android.view.SurfaceHolder

/**
 * Everything that talks to the PC, in one place: the agent control link (PcControl), PC
 * discovery, the Wi-Fi Direct link, the input sender, video and audio, and the low-latency
 * Wi-Fi lock.
 *
 * Rules that keep it predictable:
 *  - Every method is called on the main thread, and every callback from a worker thread is
 *    posted back to the main thread before it touches any state.
 *  - Each rebuild of the connection gets a new generation number; callbacks from older
 *    generations are dropped, so a component that was replaced can never act afterwards.
 *  - Settings changes are applied by comparing old and new settings: a transport change rebuilds
 *    the whole connection in a fixed order; smaller changes touch only what they affect.
 */
class SlateLinkSession(
    private val context: Context,
    private val listener: Listener,
) {
    /** The panel's highest refresh rate (120 on the Tab S9; 60/90 on other tablets). */
    private val panelHz: Int by lazy {
        runCatching { context.display?.supportedModes?.maxOfOrNull { it.refreshRate } }.getOrNull()
            ?.let { Math.round(it) }?.takeIf { it in 30..240 } ?: TABLET_REFRESH_HZ
    }

    interface Listener {
        fun onStatus(status: Status)
        fun onVideoSize(width: Int, height: Int)
        /** The PC was found at a new address (persist it as the Wi-Fi fallback). */
        fun onSettingsChanged(settings: Settings)
        fun onNeedNearbyPermission()
        fun onNeedMicPermission()
        fun onMessage(text: String)
    }

    data class Status(
        val link: String = "",
        val pc: String = "",
        val video: String = "Video: idle",
        val videoConnected: Boolean = false,
        val inputConnected: Boolean = false,
        /** The PC's screen is locked: no picture, but keystrokes still reach the lock screen. */
        val pcLocked: Boolean = false,
    )

    private val main = Handler(Looper.getMainLooper())
    private val prefs = Settings.prefs(context)
    private val discovery = PcDiscovery(context).also { it.start() }
    private val wifiLock: WifiManager.WifiLock? = context.getSystemService(WifiManager::class.java)
        ?.createWifiLock(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "SlateLink")
        ?.apply { setReferenceCounted(false) }

    @Volatile private var settings = Settings()
    private var started = false
    private var closed = false
    private var gen = 0
    private var foreground = false
    private var wasBackgrounded = false
    private var surface: SurfaceHolder? = null

    @Volatile private var input: InputSender? = null
    private val idrLock = Any()
    private var nextIdrRequestMs = 0L
    private var idrBackoffMs = 80L
    private var pc: PcControl? = null
    private var direct: DirectLink? = null
    private var directInfo: DirectLink.Info? = null
    private var audio: AudioReceiver? = null
    private var mic: MicSender? = null
    private var clipboard: ClipboardSync? = null
    private var decoder: VideoDecoderSurface? = null
    private var video: VideoStreamClient? = null
    private var status = Status()

    val current: Settings get() = settings

    // ------------------------------------------------------------------ public API (main thread)

    /** Send one input frame to the PC. Any thread. */
    fun sendInput(frame: ByteArray) {
        input?.send(frame)
    }

    fun apply(new: Settings) {
        check(Looper.myLooper() == Looper.getMainLooper())
        if (closed) return
        val old = settings
        settings = new
        if (!started || old.useUsb != new.useUsb || old.wantDirect != new.wantDirect ||
            old.pcName != new.pcName
        ) {
            started = true
            rebuildConnection()
            // Direct link switched off: tell the PC to leave it and go back to its normal Wi-Fi
            // (a new connection never sends DIRECT, but nothing else made the PC leave).
            if (old.wantDirect && !new.wantDirect) pc?.clearDirect(force = true)
            return
        }
        if (!new.useUsb && old.hostIp != new.hostIp) {
            restartInput()
            restartMic()
            restartPc()
        } else if (old.pcAuto != new.pcAuto) {
            restartPc()
        } else if (old.pcMode != new.pcMode || old.gameMode != new.gameMode) {
            pc?.requestLowRes = new.gameMode
            pc?.requestStart(new.pcMode)
        }
        // Into or out of input-only mode: stop or start the video pipeline.
        if ((old.pcMode == "pen_only") != (new.pcMode == "pen_only")) restartVideo()
        if (old.clipboard != new.clipboard || (!new.useUsb && old.hostIp != new.hostIp)) restartClipboard()
        // Game mode also switches the audio buffering (lower delay vs. never a dropout).
        if (old.audioEnabled != new.audioEnabled || old.gameMode != new.gameMode) restartAudio()
        if (old.micEnabled != new.micEnabled) restartMic()
        publish()
    }

    fun attachSurface(holder: SurfaceHolder) {
        surface = holder
        restartVideo()
    }

    fun detachSurface() {
        surface = null
        stopVideo()
    }

    fun onForeground() {
        foreground = true
        pc?.background = false
        runCatching { wifiLock?.acquire() } // low-latency Wi-Fi: no power-save naps between packets
        discovery.setActive(true)
        restartAudio()
        restartMic()
        pc?.requestStart(settings.pcMode)
        // Back from the background: the control link may be stale; reconnect at once.
        if (wasBackgrounded) pc?.kick()
        wasBackgrounded = false
        ensureDirect()
    }

    /** Files dropped on SlateLink -> the PC's Downloads/SlateLink. False if clipboard sharing is off. */
    fun sendDroppedFiles(uris: List<android.net.Uri>, done: () -> Unit): Boolean {
        val c = clipboard ?: return false
        c.sendFiles(uris, copied = false, done = done)
        return true
    }

    /** An image pasted from the keyboard -> the PC's clipboard; [sent] runs on the main thread
     *  once the PC holds it. Null when clipboard sharing is off. */
    fun pasteImage(mime: String, data: ByteArray, sent: () -> Unit): ClipboardSync.PasteResult? =
        clipboard?.pasteImage(mime, data, sent)

    /** SlateLink got focus back: Android only lets the focused app read the clipboard. */
    fun onWindowFocused() {
        clipboard?.checkTabletClipboard()
    }

    fun onBackground() {
        foreground = false
        pc?.background = true // the PC stops the session after 5 min unwatched
        wasBackgrounded = true
        runCatching { wifiLock?.release() }
        discovery.setActive(false)
        stopAudio()
        stopMic() // (Android stops background recording anyway; the mic indicator goes off)
    }

    fun micPermissionResult(granted: Boolean) {
        if (granted) {
            restartMic()
        } else {
            settings = settings.copy(micEnabled = false)
            listener.onSettingsChanged(settings)
            listener.onMessage("The tablet mic needs the Microphone permission")
        }
    }

    fun nearbyPermissionResult(granted: Boolean) {
        if (granted) ensureDirect() else listener.onMessage("Direct link needs the Nearby devices permission")
    }

    /** "Stop PC & exit": stop SlateLink on the PC (whoever started it), then close. */
    fun stopPcAndClose() {
        val ctl = pc ?: PcControl(settings.useUsb, ::pcTarget, prefs, onStatus = {})
        ctl.stopPcBlocking()
        close()
    }

    fun releaseAndClose() {
        pc?.releaseStream()
        pc = null
        close()
    }

    fun close() {
        if (closed) return
        closed = true
        gen++
        teardown()
        discovery.stop()
        runCatching { wifiLock?.release() }
    }

    // ------------------------------------------------------------------ building blocks

    /** Run [block] on the main thread, only if this generation is still current. */
    private fun post(forGen: Int, block: () -> Unit) {
        main.post { if (!closed && forGen == gen) block() }
    }

    private fun rebuildConnection() {
        gen++
        teardown()
        Log.i(TAG, "Connection: ${linkLabel()}")
        restartInput()
        restartVideo()
        if (foreground) restartAudio()
        if (foreground) restartMic()
        restartPc()
        restartClipboard()
        if (foreground) ensureDirect()
        publish()
    }

    private fun teardown() {
        pc?.close()
        pc = null
        clipboard?.close()
        clipboard = null
        direct?.stop()
        direct = null
        directInfo = null
        input?.close()
        input = null
        stopAudio()
        stopMic()
        stopVideo()
        status = status.copy(pc = "", inputConnected = false, videoConnected = false, video = "Video: idle")
    }

    private fun restartInput() {
        input?.close()
        val g = gen
        val s = settings
        input = InputSender(s.useUsb, s.hostIp) { connected ->
            post(g) {
                status = status.copy(inputConnected = connected)
                publish()
            }
        }
    }

    private fun restartVideo() {
        stopVideo()
        // Input-only mode: no video socket, decoder or codec at all (nothing competes with input).
        if (settings.pcMode == "pen_only") {
            status = status.copy(video = "Video: off (input only)", videoConnected = false)
            return
        }
        val holder = surface ?: return
        val g = gen
        val dec = VideoDecoderSurface(
            surface = holder.surface,
            onVideoSizeChanged = { w, h -> post(g) { listener.onVideoSize(w, h) } },
            onKeyframeRequest = ::requestKeyframe,
            onKeyframeAccepted = ::onKeyframeAccepted,
            refreshHz = panelHz,
        ).also { it.start() }
        decoder = dec
        video = VideoStreamClient(
            dec,
            settings.useUsb,
            selectedIp = { settings.hostIp },
            onKeyframeRequest = ::requestKeyframe,
            onNack = ::requestNack,
        ) { connected, detail ->
            post(g) {
                status = status.copy(video = detail, videoConnected = connected)
                publish()
            }
        }.also { it.start() }
    }

    private fun requestKeyframe() {
        val tx = input ?: return
        synchronized(idrLock) {
            val now = SystemClock.uptimeMillis()
            if (now < nextIdrRequestMs) return
            nextIdrRequestMs = now + idrBackoffMs
            // Back off while a keyframe request is not answered (e.g. a Wi-Fi blackout): avoid
            // flooding the link with repeated large IDR bursts. Any accepted keyframe resets it.
            idrBackoffMs = (idrBackoffMs * 2).coerceAtMost(800L)
            tx.sendKeyframeRequest()
        }
    }

    private fun onKeyframeAccepted() {
        synchronized(idrLock) {
            nextIdrRequestMs = 0L
            idrBackoffMs = 80L
        }
    }

    /** Lost RTP packets: ask the host to replay them from its short-term cache. Any thread. */
    private fun requestNack(baseSeq: Int, bits: Long) {
        input?.sendNack(baseSeq, bits)
    }

    /** Lost PC-audio packets: ask the host's audio relay to replay them. Any thread. */
    private fun requestAudioNack(baseSeq: Int, bits: Long) {
        input?.sendAudioNack(baseSeq, bits)
    }

    private fun stopVideo() {
        video?.stop()
        video = null
        decoder?.stop()
        decoder = null
    }

    private fun restartAudio() {
        stopAudio()
        if (foreground && settings.audioEnabled) {
            audio = AudioReceiver(
                settings.useUsb,
                selectedIp = { settings.hostIp },
                gameMode = settings.gameMode,
                onNack = ::requestAudioNack,
            ).also { it.start() }
        }
    }

    private fun restartMic() {
        stopMic()
        if (!foreground || !settings.micEnabled || closed) return
        if (context.checkSelfPermission(android.Manifest.permission.RECORD_AUDIO) !=
            android.content.pm.PackageManager.PERMISSION_GRANTED
        ) {
            listener.onNeedMicPermission()
            return
        }
        mic = MicSender(settings.useUsb, settings.hostIp)
    }

    private fun stopMic() {
        mic?.stop()
        mic = null
    }

    private fun stopAudio() {
        audio?.stop()
        audio = null
    }

    private fun restartPc() {
        pc?.close()
        pc = null
        status = status.copy(pc = "")
        if (!settings.pcAuto) return
        val g = gen
        pc = PcControl(
            settings.useUsb, ::pcTarget, prefs,
            onStatus = { text ->
                post(g) {
                    status = status.copy(
                        pc = text,
                        pcLocked = text == PcControl.LOCKED_STATUS || text == PcControl.LOCKED_NOSCREEN_STATUS,
                    )
                    publish()
                }
            },
            onConnectedTo = { ip -> post(g) { onPcAddress(ip) } },
        ).also { ctl ->
            ctl.requestFps = panelHz // always: stream up to the panel's own top rate (120 on the Tab S9)
            ctl.requestLowRes = settings.gameMode
            ctl.start()
            ctl.requestStart(settings.pcMode)
            directInfo?.let { ctl.requestDirect(it.name, it.passphrase) }
        }
    }

    private fun restartClipboard() {
        clipboard?.close()
        clipboard = if (settings.clipboard) {
            ClipboardSync(context, settings.useUsb, { pcTarget(null) }, prefs)
        } else null
    }

    /** Wi-Fi: where the PC is right now (what it announces; the saved address as fallback). */
    private fun pcTarget(current: String?): String {
        val s = settings
        if (prefs.getBoolean("verified_target", false)) {
            if (s.pcName.isEmpty() || s.hostIpName != s.pcName) return UNREACHABLE
            // Only the control worker may migrate. Clipboard, input and mic follow
            // onPcAddress after the new endpoint has proved the selected identity.
            if (!s.wantDirect || current == null) return s.hostIp
            val next = discovery.best(true, current, s.pcName) ?: return s.hostIp
            if (next == s.hostIp) return next
            val key = prefs.getString("pc_token", "").orEmpty()
            val state = runCatching { SlateAgent.probe(s.pcName, next, key) }.getOrNull()
            return if (state == "ready") next else s.hostIp
        }
        // Sticky: the address in use, else the last PC used (Automatic with two PCs on).
        discovery.best(preferDirect = s.wantDirect, current = current ?: s.hostIp, pcName = s.pcName)?.let { return it }
        // Not announced (yet): the saved address, but only if it belongs to the chosen PC;
        // otherwise wait (an unroutable address) rather than start SlateLink on another PC.
        return if (s.pcName.isEmpty() || s.hostIpName == s.pcName) s.hostIp else UNREACHABLE
    }

    /** PCs currently announcing themselves (for the settings' PC list). */
    fun discoveredPcs(): List<String> = discovery.pcNames()

    /** Connected to the PC at [ip]: input goes there too, and it becomes the saved fallback. */
    private fun onPcAddress(ip: String) {
        val name = if (prefs.getBoolean("verified_target", false)) settings.pcName
            else discovery.nameOf(ip) ?: settings.hostIpName.takeIf { ip == settings.hostIp }.orEmpty()
        if (settings.useUsb || (ip == settings.hostIp && name == settings.hostIpName)) return
        Log.i(TAG, "PC address is now $ip ($name)")
        settings = settings.copy(hostIp = ip, hostIpName = name)
        listener.onSettingsChanged(settings)
        restartInput()
        restartMic()
        restartClipboard() // its link still points at the old address
        publish()
    }

    private fun ensureDirect() {
        if (!settings.wantDirect || direct != null || closed) return
        if (context.checkSelfPermission(android.Manifest.permission.NEARBY_WIFI_DEVICES) !=
            android.content.pm.PackageManager.PERMISSION_GRANTED
        ) {
            listener.onNeedNearbyPermission()
            return
        }
        val g = gen
        val link = DirectLink(context)
        direct = link
        status = status.copy(pc = "Direct link: starting…")
        publish()
        link.start(
            onReady = { info ->
                post(g) {
                    if (direct !== link) return@post
                    directInfo = info
                    Log.i(TAG, "Direct link up at ${info.frequencyMhz} MHz; asking the PC to join")
                    pc?.requestDirect(info.name, info.passphrase)
                }
            },
            onError = { msg ->
                post(g) {
                    if (direct !== link) return@post
                    direct = null
                    listener.onMessage("Direct link: $msg")
                }
            },
        )
    }

    private fun linkLabel(): String {
        val s = settings
        return when {
            s.useUsb -> "USB"
            s.wantDirect -> "Direct link"
            s.pcName.isNotEmpty() -> "Wi-Fi ${s.pcName}"
            else -> "Wi-Fi ${s.hostIp}"
        }
    }

    private fun publish() {
        status = status.copy(link = linkLabel())
        listener.onStatus(status)
    }

    private companion object {
        const val TAG = "SlateLinkSession"
        /** The Tab S9's screen refresh rate: the most frames worth streaming. */
        const val TABLET_REFRESH_HZ = 120
        /** TEST-NET-1 (RFC 5737): never routed, so connections just wait and retry. */
        const val UNREACHABLE = "192.0.2.1"
    }
}
