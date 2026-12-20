package dev.slatelink.s9

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.ContentValues
import android.content.Context
import android.content.SharedPreferences
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.os.PersistableBundle
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.util.Log
import android.widget.Toast
import androidx.core.content.FileProvider
import java.io.BufferedInputStream
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.InputStream
import java.net.URLDecoder
import java.net.URLEncoder
import java.net.InetSocketAddress
import java.net.Socket
import java.security.MessageDigest
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Shared clipboard with the PC: text, images and copied files, both directions (the PC relays to
 * its paired PCs too, so it is one clipboard everywhere). Also sends files dropped on the app.
 * Files go as "FILE|DROP <batch> <i> <n> <url-encoded name> <length>\n<bytes>": FILE = copied
 * (the other side puts them on its clipboard), DROP = dropped on SlateLink (saved on the PC).
 *
 * Uses its own connection to the PC agent (same address and pairing token as [PcControl]), which
 * after `CLIPBOARD 1` carries frames "CLIP <mime> <length>\n<bytes>" both ways.
 *  - Tablet -> PC: on every clipboard change while SlateLink is on screen (Android only lets the
 *    focused app read the clipboard), and when SlateLink comes back to the front.
 *  - PC -> tablet: written straight to the Android clipboard; images through a FileProvider.
 * Clips marked sensitive (passwords) are never sent. Each side remembers the last content it got
 * from the other, so nothing echoes back.
 */
class ClipboardSync(
    private val context: Context,
    private val useUsb: Boolean,
    private val target: () -> String,
    private val prefs: SharedPreferences,
) {
    private val main = Handler(Looper.getMainLooper())
    private val clipboard = context.getSystemService(ClipboardManager::class.java)
    private val running = AtomicBoolean(true)
    /** Clip (mime to bytes) or [FilesJob]. */
    private val outbox = LinkedBlockingQueue<Any>(16)

    /** [tmp]: a cache copy made for it (deleted once its job is done). */
    private class Pick(val name: String, val size: Long, val tmp: File? = null, val open: () -> InputStream?)
    private class FilesJob(val verb: String, val files: List<Pick>, val done: () -> Unit)
    /** An image pasted from the keyboard: [sent] runs once it is on its way to the PC. */
    private class PasteJob(val mime: String, val data: ByteArray, val sent: () -> Unit) {
        val createdMs = android.os.SystemClock.uptimeMillis()
    }
    /** One entry per CLIP sent on the current connection, in order: the PasteJob waiting for
     *  the PC's "CLIPSET" (its clipboard now holds it), or null for an ordinary clip. */
    private val awaitingAck = java.util.ArrayDeque<PasteJob?>()
    @Volatile private var socket: Socket? = null
    @Volatile private var lastHash = ""        // last content exchanged (either direction)
    private var lastSeenTimestamp = 0L         // ClipDescription timestamp already handled
    private val worker = Thread({ loop() }, "SlateLink-Clipboard").apply { isDaemon = true; start() }

    private val listener = ClipboardManager.OnPrimaryClipChangedListener { checkTabletClipboard() }

    init {
        clipboard?.addPrimaryClipChangedListener(listener)
    }

    fun close() {
        running.set(false)
        clipboard?.removePrimaryClipChangedListener(listener)
        runCatching { socket?.close() }
        worker.interrupt()
        drainOutbox()
    }

    /** Jobs that will never be sent: finish them (their callers wait for done(), e.g. a drop
     *  that holds its drag permissions) and remove their cache copies. */
    private fun drainOutbox() {
        while (true) {
            val job = outbox.poll() ?: break
            if (job is FilesJob) {
                runCatching { job.done() }
                job.files.forEach { it.tmp?.delete() }
            }
        }
    }

    /** Main thread, while SlateLink has focus: send the tablet's clipboard if it changed. */
    fun checkTabletClipboard() {
        val cm = clipboard ?: return
        val desc = cm.primaryClipDescription ?: return
        if (desc.timestamp == lastSeenTimestamp) return // already handled (reading would show a toast)
        lastSeenTimestamp = desc.timestamp
        if (desc.extras?.getBoolean(FROM_PC) == true) return // the PC's own clip
        if (desc.extras?.getBoolean(ClipDescription.EXTRA_IS_SENSITIVE) == true) return // password
        val clip = runCatching { cm.primaryClip }.getOrNull() ?: return
        val item = clip.takeIf { it.itemCount > 0 }?.getItemAt(0) ?: return
        val uri = item.uri
        val imageMime = (0 until desc.mimeTypeCount).map { desc.getMimeType(it) }
            .firstOrNull { it.startsWith("image/") }
        if (uri != null && imageMime == null && desc.hasMimeType("*/*") && !desc.hasMimeType("text/*")) {
            // A copied file (not text, not an image): it goes over as a file.
            sendFiles(listOf(uri), copied = true) {}
            return
        }
        if (uri != null && imageMime != null) {
            // Read the image off the main thread (it can be large).
            Thread {
                val bytes = runCatching {
                    context.contentResolver.openInputStream(uri)?.use { readLimited(it) }
                }.getOrNull()
                if (bytes != null) queue(imageMime, bytes)
            }.start()
            return
        }
        val text = item.coerceToText(context)?.toString()
        if (!text.isNullOrEmpty()) queue("text/plain", text.toByteArray())
    }

    private fun queue(mime: String, data: ByteArray) {
        val h = hash(mime, data)
        if (h == lastHash) return // came from the PC
        lastHash = h
        outbox.removeIf { it is Pair<*, *> } // only the newest clip matters
        outbox.offer(mime to data)
    }

    /**
     * An image the on-screen keyboard pasted (its clipboard panel): it becomes the PC's
     * clipboard, sent even if it is the same as last time (the PC's may have changed since);
     * [sent] then presses Ctrl+V there. False if it can't be queued.
     */
    fun pasteImage(mime: String, data: ByteArray, sent: () -> Unit): PasteResult {
        if (data.size > MAX_BYTES) return PasteResult.TOO_BIG
        // Not connected: don't queue it, or Ctrl+V would land in whatever window has focus
        // whenever the link comes back.
        if (socket == null) return PasteResult.OFFLINE
        lastHash = hash(mime, data) // the PC's echo of it is not applied back
        return if (outbox.offer(PasteJob(mime, data, sent))) PasteResult.OK else PasteResult.BUSY
    }

    enum class PasteResult { OK, TOO_BIG, OFFLINE, BUSY }

    /**
     * Files to the PC: dropped on SlateLink (saved in its Downloads/SlateLink) or copied here.
     * Reads them off the main thread; [done] runs when they are sent (or failed).
     */
    fun sendFiles(uris: List<Uri>, copied: Boolean, done: () -> Unit) {
        Thread({
            val picks = uris.mapNotNull { pick(it) }
            if (picks.isEmpty()) {
                done()
                return@Thread
            }
            if (!outbox.offer(FilesJob(if (copied) "FILE" else "DROP", picks, done))) {
                picks.forEach { it.tmp?.delete() }
                done()
                return@Thread
            }
            if (!running.get()) drainOutbox() // close() ran while the files were being read
        }, "SlateLink-FilePick").start()
    }

    private fun pick(uri: Uri): Pick? = runCatching {
        val r = context.contentResolver
        var name = "file"
        var size = -1L
        r.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE), null, null, null)?.use { c ->
            if (c.moveToFirst()) {
                c.getString(0)?.let { name = it }
                if (!c.isNull(1)) size = c.getLong(1)
            }
        }
        name = name.replace('/', '_').ifBlank { "file" }
        if (size < 0) {
            // Unknown length: copy it to the cache first (the frame needs the length up front).
            val tmp = File(File(context.cacheDir, "outgoing").apply { mkdirs() }, "${System.nanoTime()}")
            r.openInputStream(uri)?.use { i -> tmp.outputStream().use { i.copyTo(it) } } ?: return@runCatching null
            Pick(name, tmp.length(), tmp) { tmp.inputStream() }
        } else {
            Pick(name, size) { r.openInputStream(uri) }
        }
    }.getOrNull()

    // ------------------------------------------------------------------ network

    private fun loop() {
        while (running.get()) {
            try {
                Socket().use { s ->
                    s.tcpNoDelay = true
                    s.keepAlive = true
                    s.connect(InetSocketAddress(if (useUsb) "127.0.0.1" else target(), SlateLinkConst.CONTROL_PORT), 1_500)
                    // The PC sends a keepalive line every 30 s: 90 s of nothing is a dead link
                    // (Wi-Fi roam, PC asleep); reconnect instead of waiting forever.
                    s.soTimeout = 90_000
                    socket = s
                    val input = BufferedInputStream(s.getInputStream())
                    val out = s.getOutputStream()
                    val token = prefs.getString("pc_token", "") ?: ""
                    fun exchange(line: String): String {
                        out.write((line + "\n").toByteArray())
                        out.flush()
                        return readLine(input)
                    }
                    if (!RustDeskTicket.hello(token, ::exchange).startsWith("OK") ||
                        !exchange("CLIPBOARD 1").startsWith("OK")) {
                        Thread.sleep(5_000) // not paired yet
                        return@use
                    }
                    Log.i(TAG, "Clipboard sync connected")
                    synchronized(awaitingAck) { awaitingAck.clear() } // acks are per connection
                    val sender = Thread({
                        try {
                            while (running.get() && !s.isClosed) {
                                val item = outbox.poll(30, TimeUnit.SECONDS) ?: run {
                                    out.write("\n".toByteArray()) // keepalive
                                    out.flush()
                                    null
                                } ?: continue
                                if (item is FilesJob) {
                                    sendJob(out, item)
                                    continue
                                }
                                if (item is PasteJob) {
                                    if (android.os.SystemClock.uptimeMillis() - item.createdMs > PASTE_TTL_MS) continue
                                    synchronized(awaitingAck) { awaitingAck.addLast(item) }
                                    out.write("CLIP ${item.mime} ${item.data.size}\n".toByteArray())
                                    out.write(item.data)
                                    out.flush()
                                    Log.i(TAG, "Pasted image -> PC (${item.mime}, ${item.data.size} bytes)")
                                    continue
                                }
                                val pair = item as Pair<*, *>
                                val mime = pair.first as String
                                val data = pair.second as ByteArray
                                synchronized(awaitingAck) {
                                    if (awaitingAck.size < 64) awaitingAck.addLast(null) // (an old agent never acks)
                                }
                                out.write("CLIP $mime ${data.size}\n".toByteArray())
                                out.write(data)
                                out.flush()
                                Log.i(TAG, "Clipboard -> PC ($mime, ${data.size} bytes)")
                            }
                        } catch (_: Exception) {
                            runCatching { s.close() }
                        }
                    }, "SlateLink-ClipboardTx").apply { isDaemon = true; start() }
                    try {
                        val received = mutableListOf<Uri>()
                        var batch = ""
                        while (running.get()) {
                            val header = readLine(input).split(" ")
                            if (header.size == 6 && header[0] == "FILE") {
                                val n = header[5].toLongOrNull() ?: break
                                if (n < 0 || n > MAX_FILE_BYTES) break // (PC caps it too)
                                if (header[1] != batch) { batch = header[1]; received.clear() }
                                saveIncoming(input, URLDecoder.decode(header[4], "UTF-8"), n)?.let { received.add(it) }
                                if (header[2].toIntOrNull()?.plus(1) == header[3].toIntOrNull()) {
                                    val uris = received.toList()
                                    received.clear()
                                    main.post { if (running.get()) filesFromPc(uris) }
                                }
                                continue
                            }
                            if (header.size == 1 && header[0] == "CLIPSET") {
                                val job = synchronized(awaitingAck) { awaitingAck.pollFirst() }
                                // Only a fresh paste: a late one would land in another window.
                                if (job != null && android.os.SystemClock.uptimeMillis() - job.createdMs <= PASTE_TTL_MS) {
                                    main.post(job.sent)
                                }
                                continue
                            }
                            if (header.size != 3 || header[0] != "CLIP") continue
                            val n = header[2].toIntOrNull() ?: break
                            if (n < 0 || n > MAX_BYTES) break
                            val data = ByteArray(n)
                            var got = 0
                            while (got < n) {
                                val r = input.read(data, got, n - got)
                                if (r < 0) throw java.io.EOFException()
                                got += r
                            }
                            val mime = header[1]
                            // Images (up to 25 MB) are written to disk here, on the network
                            // thread, never on the UI thread (that stalled the picture).
                            val image = if (mime.startsWith("image/")) saveImage(mime, data) else null
                            if (mime.startsWith("image/") && image == null) continue
                            main.post { if (running.get()) applyFromPc(mime, data, image) }
                        }
                    } finally {
                        sender.interrupt()
                    }
                }
            } catch (_: InterruptedException) {
                break
            } catch (e: Exception) {
                if (!running.get()) break
                runCatching { Thread.sleep(2_000) }
            } finally {
                socket = null
            }
        }
    }

    private fun sendJob(out: java.io.OutputStream, job: FilesJob) {
        try {
            val batch = java.lang.Long.toHexString(System.nanoTime())
            job.files.forEachIndexed { i, f ->
                // %20, not '+': the PC decodes percent-escapes only (else spaces became '+').
                val name = URLEncoder.encode(f.name, "UTF-8").replace("+", "%20")
                out.write("${job.verb} $batch $i ${job.files.size} $name ${f.size}\n".toByteArray())
                val input = f.open() ?: throw java.io.IOException("can't read ${f.name}")
                input.use {
                    var left = f.size
                    val buf = ByteArray(256 * 1024)
                    while (left > 0) {
                        val r = it.read(buf, 0, minOf(buf.size.toLong(), left).toInt())
                        if (r < 0) throw java.io.IOException("${f.name} ended early")
                        out.write(buf, 0, r)
                        left -= r
                    }
                }
            }
            out.flush()
            Log.i(TAG, "Files -> PC (${job.verb}, ${job.files.size})")
            main.post { toast(if (job.verb == "DROP") "Sent ${job.files.size} file(s) to the PC (Downloads/SlateLink)" else "Copied file(s) sent to the PC") }
        } finally {
            job.done()
            // Only this job's copies: another job may be queued with its own.
            job.files.forEach { it.tmp?.delete() }
        }
    }

    /** One incoming file -> Download/SlateLink (subfolders kept). Null if it couldn't be saved. */
    private fun saveIncoming(input: InputStream, rel: String, size: Long): Uri? {
        val parts = rel.split('/').filter { it.isNotEmpty() && it != "." && it != ".." }
        val name = parts.lastOrNull() ?: "file"
        val dir = (listOf("Download", "SlateLink") + parts.dropLast(1)).joinToString("/")
        val r = context.contentResolver
        val uri = runCatching {
            r.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, ContentValues().apply {
                put(MediaStore.Downloads.DISPLAY_NAME, name)
                put(MediaStore.Downloads.RELATIVE_PATH, dir)
                put(MediaStore.Downloads.IS_PENDING, 1)
            })
        }.getOrNull()
        val out = uri?.let { runCatching { r.openOutputStream(it) }.getOrNull() }
        var left = size
        val buf = ByteArray(256 * 1024)
        try {
            out.use { o ->
                while (left > 0) { // always consume the bytes, saved or not
                    val n = input.read(buf, 0, minOf(buf.size.toLong(), left).toInt())
                    if (n < 0) throw java.io.EOFException()
                    o?.write(buf, 0, n)
                    left -= n
                }
            }
        } catch (e: Exception) {
            // Don't leave a half-written, forever-pending entry in Downloads.
            uri?.let { runCatching { r.delete(it, null, null) } }
            throw e
        }
        if (uri == null || out == null) return null
        r.update(uri, ContentValues().apply { put(MediaStore.Downloads.IS_PENDING, 0) }, null, null)
        return uri
    }

    private fun filesFromPc(uris: List<Uri>) {
        if (uris.isEmpty()) return
        val cm = clipboard
        if (cm != null) {
            val clip = ClipData.newUri(context.contentResolver, "PC files", uris[0])
            uris.drop(1).take(99).forEach { clip.addItem(ClipData.Item(it)) }
            clip.description.extras = PersistableBundle().apply { putBoolean(FROM_PC, true) }
            cm.setPrimaryClip(clip)
            lastSeenTimestamp = cm.primaryClipDescription?.timestamp ?: lastSeenTimestamp
        }
        Log.i(TAG, "Files <- PC (${uris.size})")
        toast("Got ${uris.size} file(s) from the PC: Downloads/SlateLink (also copied)")
    }

    private fun toast(text: String) = Toast.makeText(context, text, Toast.LENGTH_SHORT).show()

    // ------------------------------------------------------------------ PC -> tablet

    private fun applyFromPc(mime: String, data: ByteArray, image: Uri?) {
        val cm = clipboard ?: return
        val h = hash(mime, data)
        if (h == lastHash) return
        lastHash = h
        val clip = if (mime.startsWith("image/")) {
            val uri = image ?: return
            ClipData.newUri(context.contentResolver, "PC image", uri)
        } else {
            ClipData.newPlainText("PC", String(data, Charsets.UTF_8))
        }
        clip.description.extras = PersistableBundle().apply { putBoolean(FROM_PC, true) }
        cm.setPrimaryClip(clip)
        // Our own write: its change event must not be sent back.
        lastSeenTimestamp = cm.primaryClipDescription?.timestamp ?: lastSeenTimestamp
        Log.i(TAG, "Clipboard <- PC ($mime, ${data.size} bytes)")
    }

    private fun saveImage(mime: String, data: ByteArray): Uri? = runCatching {
        val dir = File(context.cacheDir, "clipboard").apply { mkdirs() }
        dir.listFiles()?.forEach { it.delete() } // keep only the current one
        val ext = mime.substringAfter('/').substringBefore(';').ifEmpty { "png" }
        val file = File(dir, "pc-${System.currentTimeMillis()}.$ext")
        file.writeBytes(data)
        FileProvider.getUriForFile(context, "${context.packageName}.clipboard", file)
    }.getOrNull()

    // ------------------------------------------------------------------ helpers

    private fun readLine(input: InputStream): String {
        val buf = ByteArrayOutputStream(64)
        while (true) {
            val b = input.read()
            if (b < 0) throw java.io.EOFException()
            if (b == '\n'.code) return buf.toString(Charsets.UTF_8.name()).trim()
            if (buf.size() > 4096) throw java.io.IOException("header too long")
            buf.write(b)
        }
    }

    private fun readLimited(input: InputStream): ByteArray? {
        val out = ByteArrayOutputStream()
        val chunk = ByteArray(64 * 1024)
        while (true) {
            val n = input.read(chunk)
            if (n < 0) return out.toByteArray()
            out.write(chunk, 0, n)
            if (out.size() > MAX_BYTES) return null
        }
    }

    private fun hash(mime: String, data: ByteArray): String {
        val md = MessageDigest.getInstance("SHA-256")
        md.update(mime.substringBefore('/').toByteArray())
        md.update(0)
        md.update(data)
        return md.digest().joinToString("") { "%02x".format(it) }
    }

    private companion object {
        const val TAG = "SlateLinkClipboard"
        const val MAX_BYTES = 25 * 1024 * 1024
        /** A keyboard paste older than this is not pasted any more (it would surprise). */
        const val PASTE_TTL_MS = 10_000L
        const val MAX_FILE_BYTES = 4L * 1024 * 1024 * 1024
        const val FROM_PC = "dev.slatelink.s9.FROM_PC"
    }
}
