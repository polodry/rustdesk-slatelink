package dev.slatelink.s9

import android.content.Context
import android.net.wifi.WifiManager
import android.os.SystemClock
import android.util.Log
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetSocketAddress
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Finds the PC automatically: the SlateLink agent broadcasts "SLATELINK-PC 1 <name>" to UDP
 * :7424 every second on every network it is on. Whatever address the PC currently has (home
 * Wi-Fi, direct link, after a DHCP change) is picked up without typing an IP.
 */
class PcDiscovery(context: Context) {
    private val seen = ConcurrentHashMap<String, Long>() // ip -> last beacon (uptime ms)
    private val names = ConcurrentHashMap<String, String>() // ip -> PC name (its hostname)
    private val running = AtomicBoolean(false)
    private var worker: Thread? = null
    @Volatile private var socket: DatagramSocket? = null
    private val lock: WifiManager.MulticastLock? =
        context.applicationContext.getSystemService(WifiManager::class.java)
            ?.createMulticastLock("SlateLink-discovery")?.apply { setReferenceCounted(false) }

    fun start() {
        if (running.getAndSet(true)) return
        runCatching { lock?.acquire() } // some Wi-Fi chips filter broadcasts without it
        worker = Thread({ loop() }, "SlateLink-Discovery").apply { isDaemon = true; start() }
    }

    /**
     * Hold the multicast lock only while SlateLink is in front: held, it keeps the Wi-Fi radio
     * waking for every broadcast (power-save off for them). Beacons repeat every second, so the
     * PC is seen again within a second of coming back.
     */
    fun setActive(active: Boolean) {
        if (!running.get()) return
        runCatching { if (active) lock?.acquire() else lock?.release() }
    }

    fun stop() {
        running.set(false)
        runCatching { socket?.close() }
        runCatching { lock?.release() }
        worker = null
    }

    /**
     * PC address to use (announced within the last 5 s), or null if none.
     * Sticky: keeps [current] while it is still announced, so a PC on two networks (Ethernet +
     * Wi-Fi) doesn't make the connection hop. [preferDirect]: move to the direct link's address
     * as soon as it appears; otherwise the direct link is only used when nothing else is seen.
     */
    fun best(preferDirect: Boolean, current: String?, pcName: String = ""): String? {
        val now = SystemClock.uptimeMillis()
        // A chosen PC: only its addresses count (another PC on the network is never used).
        val fresh = seen.filterValues { now - it < 5_000 }.keys
            .filter { pcName.isEmpty() || names[it].equals(pcName, ignoreCase = true) }.toSet()
        val direct = fresh.filter { it.startsWith(DIRECT_PREFIX) }
        val normal = fresh - direct.toSet()
        val wanted = if (preferDirect) direct.ifEmpty { normal } else normal.ifEmpty { direct }
        if (current != null && current in wanted) return current
        return wanted.minOrNull() // deterministic pick
    }

    /** Name of the PC announcing from [ip], if seen. */
    fun nameOf(ip: String): String? = names[ip]

    /** Names of the PCs announced within the last 5 s, sorted. */
    fun pcNames(): List<String> {
        val now = SystemClock.uptimeMillis()
        return seen.filterValues { now - it < 5_000 }.keys.mapNotNull { names[it] }.distinct().sorted()
    }

    private fun loop() {
        val buf = ByteArray(256)
        while (running.get()) {
            try {
                DatagramSocket(null).use { s ->
                    s.reuseAddress = true
                    s.broadcast = true
                    s.bind(InetSocketAddress(PORT))
                    socket = s
                    while (running.get()) {
                        val pkt = DatagramPacket(buf, buf.size)
                        s.receive(pkt)
                        val text = String(pkt.data, 0, pkt.length)
                        if (text.startsWith("SLATELINK-PC ")) {
                            val ip = pkt.address.hostAddress ?: continue
                            // "SLATELINK-PC 1 <name>"
                            val name = text.trim().split(' ', limit = 3).getOrNull(2)?.trim().orEmpty()
                            if (name.isNotEmpty()) names[ip] = name
                            if (seen.put(ip, SystemClock.uptimeMillis()) == null) Log.i(TAG, "PC '$name' found at $ip")
                        }
                    }
                }
            } catch (e: Exception) {
                if (running.get()) runCatching { Thread.sleep(1_000) }
            } finally {
                socket = null
            }
        }
    }

    companion object {
        const val TAG = "SlateLinkDiscovery"
        const val PORT = SlateLinkConst.BEACON_PORT
        const val DIRECT_PREFIX = SlateLinkConst.DIRECT_PREFIX
    }
}
