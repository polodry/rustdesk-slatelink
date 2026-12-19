package dev.slatelink.s9

import android.annotation.SuppressLint
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaRecorder
import android.media.audiofx.AcousticEchoCanceler
import android.media.audiofx.NoiseSuppressor
import android.os.Process
import android.util.Log
import java.io.OutputStream
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.Socket
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.abs

/**
 * The tablet's microphone -> the PC, where it is the "SlateLink Tablet Mic" input. Raw 48 kHz
 * mono 16-bit PCM in 10 ms chunks (no codec: no delay, ~0.8 Mbit/s):
 *  - USB: TCP to 127.0.0.1 (adb reverse): "SLM1", then the stream
 *  - Wi-Fi: UDP "Sm" 1 0 <seq u32 LE> <PCM>, sent from (and to) [SlateLinkConst.MIC_PORT], so
 *    the PC's own datagrams to that port open its firewall for these.
 * The plain mic source with the tablet's echo canceller and noise suppressor attached (they keep
 * the PC audio it is playing out of the mic). Not VOICE_COMMUNICATION: on the Tab S9 that path
 * delivers only silence (digital zeros) after the first seconds unless a call is active.
 * Needs RECORD_AUDIO (asked for before this is created). Runs only while SlateLink is in front.
 */
class MicSender(private val useUsb: Boolean, private val host: String) {
    private val running = AtomicBoolean(true)
    @Volatile private var closeable: AutoCloseable? = null
    private val worker = Thread({ run() }, "SlateLink-Mic").apply { isDaemon = true; start() }

    fun stop() {
        running.set(false)
        runCatching { closeable?.close() }
        worker.interrupt()
        // Don't freeze the UI thread/background transition waiting for AudioRecord to drain.
        if (android.os.Looper.myLooper() != android.os.Looper.getMainLooper()) {
            runCatching { worker.join(400) }
        }
    }

    private fun run() {
        Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
        // The mic can fail mid-session (audio server restart, another app took it, no network
        // yet): start it again rather than staying silent until the setting is toggled.
        while (running.get()) {
            runOnce()
            if (!running.get()) break
            try { Thread.sleep(2_000) } catch (_: InterruptedException) { break }
        }
    }

    @SuppressLint("MissingPermission") // checked by SlateLinkSession before starting
    private fun runOnce() {
        val min = AudioRecord.getMinBufferSize(RATE, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT)
        val record = runCatching {
            AudioRecord(
                MediaRecorder.AudioSource.MIC, RATE, AudioFormat.CHANNEL_IN_MONO,
                AudioFormat.ENCODING_PCM_16BIT, maxOf(min, CHUNK * 8),
            )
        }.getOrNull()
        if (record == null || record.state != AudioRecord.STATE_INITIALIZED) {
            Log.w(TAG, "Microphone unavailable")
            record?.release()
            return
        }
        val effects = listOfNotNull(
            if (AcousticEchoCanceler.isAvailable()) AcousticEchoCanceler.create(record.audioSessionId) else null,
            if (NoiseSuppressor.isAvailable()) NoiseSuppressor.create(record.audioSessionId) else null,
        ).onEach { runCatching { it.enabled = true } }
        try {
            record.startRecording()
            Log.i(TAG, "Microphone -> PC (${if (useUsb) "USB" else "Wi-Fi"})")
            if (useUsb) runUsb(record) else runWifi(record)
        } catch (e: Exception) {
            if (running.get()) Log.w(TAG, "Microphone stopped: $e")
        } finally {
            runCatching { record.stop() }
            record.release()
            effects.forEach { runCatching { it.release() } }
        }
    }

    /** Reads one 10 ms chunk into [buf] at [offset]; false once stopped. */
    private fun readChunk(record: AudioRecord, buf: ByteArray, offset: Int): Boolean {
        var got = 0
        while (got < CHUNK) {
            if (!running.get()) return false
            val n = record.read(buf, offset + got, CHUNK - got)
            if (n < 0) throw java.io.IOException("AudioRecord.read: $n")
            got += n
        }
        trackLevel(buf, offset)
        return true
    }

    private var peak = 0
    private var chunks = 0

    /** Logs the loudest sample of the first 10 s once (0 = the mic is muted or blocked). */
    private fun trackLevel(buf: ByteArray, offset: Int) {
        if (chunks > 1000) return
        var i = offset
        while (i < offset + CHUNK) {
            val v = abs(((buf[i + 1].toInt() shl 8) or (buf[i].toInt() and 0xFF)).toShort().toInt())
            if (v > peak) peak = v
            i += 2
        }
        if (++chunks == 1000) Log.i(TAG, "Mic level: peak $peak in the first 10 s")
    }

    private fun runWifi(record: AudioRecord) {
        val socket = DatagramSocket(null).apply {
            reuseAddress = true
            bind(InetSocketAddress(SlateLinkConst.MIC_PORT))
            trafficClass = 0xB8 // DSCP EF (voice)
        }
        closeable = socket
        socket.use {
            val dest = InetSocketAddress(InetAddress.getByName(host), SlateLinkConst.MIC_PORT)
            val buf = ByteArray(8 + CHUNK)
            buf[0] = 'S'.code.toByte(); buf[1] = 'm'.code.toByte(); buf[2] = 1
            var seq = 0
            val packet = DatagramPacket(buf, buf.size, dest)
            while (readChunk(record, buf, 8)) {
                seq++
                buf[4] = seq.toByte(); buf[5] = (seq ushr 8).toByte()
                buf[6] = (seq ushr 16).toByte(); buf[7] = (seq ushr 24).toByte()
                runCatching { socket.send(packet) } // (no route for a moment: keep going)
            }
        }
    }

    private fun runUsb(record: AudioRecord) {
        val buf = ByteArray(CHUNK)
        while (running.get()) {
            val out: OutputStream
            val s = Socket()
            try {
                s.tcpNoDelay = true
                s.connect(InetSocketAddress("127.0.0.1", SlateLinkConst.MIC_PORT), 1_000)
                closeable = s
                out = s.getOutputStream()
                out.write("SLM1".toByteArray())
            } catch (e: Exception) {
                runCatching { s.close() }
                if (!running.get()) return
                // PC not ready yet: keep the recorder drained meanwhile (no stale audio later).
                val until = System.currentTimeMillis() + 2_000
                while (System.currentTimeMillis() < until) if (!readChunk(record, buf, 0)) return
                continue
            }
            val since = System.currentTimeMillis()
            try {
                while (readChunk(record, buf, 0)) out.write(buf)
            } catch (e: Exception) {
                if (!running.get()) return
            } finally {
                runCatching { s.close() }
            }
            // adb accepts the tunnelled connection even when nothing listens on the PC; it is
            // then dropped at once. Don't reconnect in a tight loop: wait as for a refused one.
            if (System.currentTimeMillis() - since < 1_000) {
                val until = System.currentTimeMillis() + 2_000
                while (System.currentTimeMillis() < until) if (!readChunk(record, buf, 0)) return
            }
        }
    }

    private companion object {
        const val TAG = "SlateLinkMic"
        const val RATE = 48_000
        const val CHUNK = 960 // 10 ms of 48 kHz mono 16-bit
    }
}
