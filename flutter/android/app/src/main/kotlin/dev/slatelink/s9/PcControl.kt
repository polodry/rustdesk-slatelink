package dev.slatelink.s9

import android.content.SharedPreferences
import android.util.Log
import java.io.BufferedReader
import java.io.InputStreamReader
import java.io.OutputStream
import java.net.InetSocketAddress
import java.net.Socket
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Talks to the SlateLink agent on the PC (TCP :7423) so the PC side starts when this app opens
 * and stops when it closes, without touching the PC.
 *  - USB: 127.0.0.1 through the `adb reverse` tunnel the agent keeps up while plugged in.
 *  - Wi-Fi: the PC's address, found automatically (PcDiscovery beacons; typed IP as fallback);
 *    authorised by a pairing token the agent hands out over USB.
 * The session lives as long as this connection: if the app is closed or killed, the agent
 * stops SlateLink a few seconds later.
 */
class PcControl(
    private val useUsbTunnel: Boolean,
    /** Wi-Fi: address to reach the PC at, given the one currently connected to (or null). */
    private val target: (String?) -> String,
    private val prefs: SharedPreferences,
    private val onStatus: (String) -> Unit,
    /** Wi-Fi: connected to the PC at this address (the input path should use it too). */
    private val onConnectedTo: (String) -> Unit = {},
) {
    private val running = AtomicBoolean(false)
    @Volatile private var releasing = false
    private val commands = LinkedBlockingQueue<String>()
    private var worker: Thread? = null
    @Volatile private var socket: Socket? = null
    @Volatile private var wantedMode: String? = null // non-null = PC should be running
    @Volatile private var connectedIp: String? = null
    @Volatile private var direct: Pair<String, String>? = null // ssid, psk to hand the PC

    fun start() {
        if (running.getAndSet(true)) return
        worker = Thread({ loop() }, "SlateLink-PcControl").apply { isDaemon = true; start() }
    }

    /** Frame rate to ask the PC for (the tablet's screen rate; 0 = the PC's setting). */
    @Volatile var requestFps: Int = 0
    /** App in the background (screen off): PINGs say so, so the PC ends an unwatched session. */
    @Volatile var background: Boolean = false
    /** Game mode: the PC scales the stream down (1280x800) so CPU encoding keeps up. */
    @Volatile var requestLowRes: Boolean = false

    /** Ask the PC to start (or keep running) SlateLink. [mode] = "pc" to use the PC's setting. */
    fun requestStart(mode: String) {
        wantedMode = mode
        commands.offer(mode)
    }

    /** Ask the PC to join the tablet's direct link (sent now if connected, else on connect). */
    fun requestDirect(ssid: String, psk: String) {
        direct = ssid to psk
        pendingUndirect = false
        commands.offer(DIRECT_CMD)
    }

    /** Direct link turned off: the PC goes back to its normal Wi-Fi. [force]: even if this
     *  connection never asked it to join (a new connection after the setting changed). */
    fun clearDirect(force: Boolean = false) {
        if (direct == null && !force) return
        direct = null
        pendingUndirect = true // survives the command reset on (re)connect until it is sent
        commands.offer(UNDIRECT_CMD)
    }

    @Volatile private var pendingUndirect = false

    /** Reconnect now (e.g. back from background: the old connection may be stale). */
    fun kick() {
        runCatching { socket?.close() }
    }

    /** Stop SlateLink on the PC. Returns once the PC confirmed (or after ~2 s). */
    fun stopPcBlocking() {
        wantedMode = null
        val done = Thread {
            runCatching {
                openSocket(700).use { s ->
                    val (out, reader) = s.getOutputStream() to BufferedReader(InputStreamReader(s.getInputStream()))
                    if (hello(out, reader)) send(out, reader, "STOP")
                }
            }
        }
        done.start()
        runCatching { done.join(1_000) }
    }

    /** Ends the session: the agent stops SlateLink on the PC after a short grace period. */
    /** Wake the authenticated worker to release its own stream without blocking the UI. */
    fun releaseStream() {
        releasing = true
        running.set(false)
        commands.offer("")
    }

    fun close() {
        running.set(false)
        runCatching { socket?.close() }
        worker?.interrupt()
        worker = null
    }

    private fun openSocket(timeoutMs: Int): Socket = Socket().apply {
        tcpNoDelay = true
        // Longer than the agent's lease grace margin: a brief Wi-Fi stall must not tear down
        // the control link (which used to stop and restart the PC session for a few seconds).
        soTimeout = 15_000
        connect(InetSocketAddress(if (useUsbTunnel) "127.0.0.1" else target(connectedIp), PORT), timeoutMs)
    }

    private fun send(out: OutputStream, reader: BufferedReader, line: String): String {
        out.write("$line\n".toByteArray())
        out.flush()
        return reader.readLine() ?: throw java.io.EOFException("agent closed")
    }

    private fun hello(out: OutputStream, reader: BufferedReader, ip: String = ""): Boolean {
        val token = prefs.getString("pc_token", "") ?: ""
        val reply = RustDeskTicket.hello(token) { send(out, reader, it) }
        if (!reply.startsWith("OK")) {
            onStatus("PC: sign in with RustDesk or pair via USB")
            return false
        }
        Regex("token=(\\S+)").find(reply)?.groupValues?.get(1)?.let { t ->
            if (useUsbTunnel && !token.startsWith("RL1:") && t != token) prefs.edit().putString("pc_token", t).apply()
        }
        WakeOnLan.rememberFromHello(prefs, reply, ip)
        return true
    }

    /** Wi-Fi mode but plugged in: pair through the USB tunnel so Wi-Fi works later. */
    private fun pairOverUsbIfPossible() {
        if (useUsbTunnel || !prefs.getString("pc_token", "").isNullOrEmpty()) return
        runCatching {
            Socket().use { s ->
                s.soTimeout = 2_000
                s.connect(InetSocketAddress("127.0.0.1", PORT), 500)
                val reader = BufferedReader(InputStreamReader(s.getInputStream()))
                val reply = send(s.getOutputStream(), reader, "HELLO 1")
                Regex("token=(\\S+)").find(reply)?.groupValues?.get(1)?.let { t ->
                    prefs.edit().putString("pc_token", t).apply()
                    Log.i(TAG, "Paired with the PC over USB")
                }
            }
        }
    }

    private fun loop() {
        var announcedOffline = false
        while (running.get()) {
            pairOverUsbIfPossible()
            try {
                openSocket(1_500).use { s ->
                    socket = s
                    val out = s.getOutputStream()
                    val reader = BufferedReader(InputStreamReader(s.getInputStream()))
                    if (!hello(out, reader, s.inetAddress.hostAddress ?: "")) {
                        runCatching { Thread.sleep(5_000) }
                        return@use
                    }
                    announcedOffline = false
                    val ip = s.inetAddress.hostAddress ?: ""
                    connectedIp = ip
                    if (!useUsbTunnel) onConnectedTo(ip)
                    // (Re)connected: re-assert what we want.
                    commands.clear()
                    wantedMode?.let { commands.offer(it) }
                    if (direct != null) commands.offer(DIRECT_CMD)
                    if (pendingUndirect) commands.offer(UNDIRECT_CMD)
                    var lastStartMs = 0L
                    while (running.get()) {
                        // A better address appeared (e.g. the direct link came up): move there.
                        if (!useUsbTunnel && target(ip) != ip) {
                            Log.i(TAG, "Moving the control link to the verified address")
                            break
                        }
                        val mode = commands.poll(2, TimeUnit.SECONDS)
                        if (!running.get()) break
                        if (mode == DIRECT_CMD) {
                            val (ssid, psk) = direct ?: continue
                            val r = send(out, reader, "DIRECT ssid=$ssid psk=$psk")
                            onStatus(if (r.startsWith("OK")) "PC: joining direct link…" else "PC: ${r.removePrefix("ERR ")}")
                            continue
                        }
                        if (mode == UNDIRECT_CMD) {
                            if (pendingUndirect) {
                                send(out, reader, "UNDIRECT")
                                pendingUndirect = false
                            }
                            continue
                        }
                        if (mode != null) lastStartMs = android.os.SystemClock.uptimeMillis()
                        val reply = if (mode != null) {
                            onStatus("PC: starting…")
                            val transport = if (useUsbTunnel) "usb" else "wifi"
                            val modeArg = if (mode == "pc") "" else " mode=$mode"
                            val fpsArg = requestFps.let { if (it > 0) " fps=$it" else "" }
                            val lowResArg = if (requestLowRes) " lowres=1" else ""
                            send(out, reader, "START transport=$transport$modeArg$fpsArg$lowResArg")
                        } else {
                            send(out, reader, if (background) "PING bg=1" else "PING")
                        }
                        // "OK <state>[ note=<why the PC can't be shown, for the user>]"
                        val note = reply.substringAfter(" note=", "")
                        val base = reply.substringBefore(" note=")
                        onStatus(
                            when (base) {
                                "OK running" -> if (note.isEmpty()) "PC: running" else "PC: $note"
                                "OK running locked" -> LOCKED_STATUS
                                "OK running locked noscreen" -> LOCKED_NOSCREEN_STATUS
                                "OK stopped-by-user" -> "PC: stopped (reopen the app to start again)"
                                "OK stopped" -> if (note.isEmpty()) "PC: stopped" else "PC: $note"
                                else -> "PC: ${reply.removePrefix("ERR ")}"
                            }
                        )
                        // The session ended on its own (crash, PC hiccup) while we still want it:
                        // ask again, at most every 5 s. A user STOP is respected.
                        if (base == "OK stopped-by-user") wantedMode = null // until the app reopens
                        val wanted = wantedMode
                        if (base == "OK stopped" && wanted != null &&
                            android.os.SystemClock.uptimeMillis() - lastStartMs > 5_000
                        ) {
                            commands.offer(wanted)
                        }
                    }
                    if (releasing) send(out, reader, "RELEASE")
                }
            } catch (_: InterruptedException) {
                break
            } catch (e: Exception) {
                if (!running.get()) break
                if (!announcedOffline) {
                    Log.i(TAG, "PC agent not reachable: ${e.message}")
                    onStatus(if (useUsbTunnel) "PC: agent offline (USB)" else "PC: searching…")
                    announcedOffline = true
                }
                runCatching { Thread.sleep(1_000) }
            } finally {
                socket = null
            }
        }
    }

    companion object {
        private const val TAG = "SlateLinkPc"
        /** Status text while the PC's screen is locked (SlateLinkSession checks for it). */
        const val LOCKED_STATUS = "PC: locked"
        /** Locked with no monitor at all: GNOME's lock screen has nowhere to appear. */
        const val LOCKED_NOSCREEN_STATUS = "PC: locked (no screen)"
        private const val PORT = SlateLinkConst.CONTROL_PORT
        private const val DIRECT_CMD = "\u0000direct"
        private const val UNDIRECT_CMD = "\u0000undirect"
    }
}
