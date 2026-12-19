package dev.slatelink.s9

import android.content.Context
import android.content.SharedPreferences
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.util.Log
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.Inet4Address
import java.net.InetAddress

/**
 * Wake-on-LAN: wakes a sleeping or powered-off PC with a "magic packet" (6 x 0xFF, then the
 * network card's MAC 16 times) broadcast on the local network.
 *
 * The agent reports the PC's MACs in its HELLO reply ("host=<name> mac=<a,b>"); they are kept
 * per PC name, with the PC's last address, so a PC can be woken after it has gone quiet.
 * The PC's network card must have wake-on-LAN enabled (fedora-setup/install-fedora.sh does it).
 */
object WakeOnLan {
    private const val TAG = "SlateLinkWake"
    private const val KEY = "wol_hosts" // "host|mac,mac|ip;host|mac|ip"
    private val MAC_RE = Regex("[0-9a-f]{2}(:[0-9a-f]{2}){5}")

    data class Pc(val host: String, val macs: List<String>, val ip: String)

    /** Parse "host=<name> mac=<a,b>" from an agent's HELLO reply and remember it. */
    fun rememberFromHello(prefs: SharedPreferences, reply: String, ip: String) {
        val host = Regex("(?:^| )host=(\\S+)").find(reply)?.groupValues?.get(1) ?: return
        val macs = Regex("(?:^| )mac=(\\S+)").find(reply)?.groupValues?.get(1)
            ?.split(',')?.map { it.lowercase() }?.filter { MAC_RE.matches(it) }.orEmpty()
        if (macs.isEmpty() || host.any { it == '|' || it == ';' }) return
        // Loopback (USB tunnel) says nothing about the PC's LAN address: keep the old one.
        val lanIp = ip.takeUnless { it.isEmpty() || it.startsWith("127.") }
        synchronized(this) {
            val all = load(prefs).associateBy { it.host }.toMutableMap()
            val pc = Pc(host, macs, lanIp ?: all[host]?.ip.orEmpty())
            if (all[host] == pc) return
            all[host] = pc
            prefs.edit().putString(KEY, all.values.joinToString(";") { "${it.host}|${it.macs.joinToString(",")}|${it.ip}" }).apply()
        }
    }

    fun load(prefs: SharedPreferences): List<Pc> =
        prefs.getString(KEY, "").orEmpty().split(';').mapNotNull { e ->
            val f = e.split('|')
            if (f.size < 2 || f[0].isEmpty()) return@mapNotNull null
            val macs = f[1].split(',').filter { MAC_RE.matches(it) }
            if (macs.isEmpty()) null else Pc(f[0], macs, f.getOrElse(2) { "" })
        }

    /** PCs a Wake button should wake: the chosen PC, or every known one when none is chosen. */
    fun targets(prefs: SharedPreferences, pcName: String): List<Pc> =
        load(prefs).filter { pcName.isEmpty() || it.host == pcName }

    /** Send magic packets (off the main thread) for [pcs]; a few repeats, as UDP may drop. */
    fun wake(context: Context, pcs: List<Pc>) {
        if (pcs.isEmpty()) return
        val app = context.applicationContext
        Thread({
            runCatching {
                val dests = destinations(app, pcs)
                DatagramSocket().use { s ->
                    s.broadcast = true
                    repeat(3) { round ->
                        for (pc in pcs) for (mac in pc.macs) {
                            val pkt = magic(mac) ?: continue
                            for (addr in dests) for (port in intArrayOf(9, 7)) {
                                runCatching { s.send(DatagramPacket(pkt, pkt.size, addr, port)) }
                            }
                        }
                        if (round < 2) Thread.sleep(150)
                    }
                }
                Log.i(TAG, "Wake-on-LAN sent to ${pcs.joinToString { it.host }} via ${dests.joinToString { it.hostAddress.orEmpty() }}")
                Unit
            }.onFailure { Log.w(TAG, "Wake-on-LAN failed: ${it.message}") }
        }, "SlateLink-Wake").apply { isDaemon = true; start() }
    }

    internal fun magic(mac: String): ByteArray? {
        val b = mac.split(':').mapNotNull { it.toIntOrNull(16)?.toByte() }
        if (b.size != 6) return null
        return ByteArray(6 + 16 * 6).also { out ->
            for (i in 0 until 6) out[i] = 0xFF.toByte()
            for (r in 0 until 16) for (i in 0 until 6) out[6 + r * 6 + i] = b[i]
        }
    }

    /** Limited broadcast, the Wi-Fi subnet's broadcast and each PC's last address (if its ARP
     *  entry is still cached, a sleeping PC is woken by a unicast packet too). */
    private fun destinations(context: Context, pcs: List<Pc>): List<InetAddress> {
        val out = linkedSetOf<InetAddress>(InetAddress.getByName("255.255.255.255"))
        runCatching {
            val cm = context.getSystemService(ConnectivityManager::class.java)
            for (net in cm.allNetworks) {
                val caps = cm.getNetworkCapabilities(net) ?: continue
                if (!caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) &&
                    !caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
                ) continue
                for (la in cm.getLinkProperties(net)?.linkAddresses.orEmpty()) {
                    val a = la.address as? Inet4Address ?: continue
                    val prefix = la.prefixLength
                    if (prefix !in 1..30) continue
                    val ip = a.address.fold(0) { acc, x -> (acc shl 8) or (x.toInt() and 0xFF) }
                    val brd = ip or ((1 shl (32 - prefix)) - 1)
                    out += InetAddress.getByAddress(ByteArray(4) { i -> (brd ushr (24 - 8 * i)).toByte() })
                }
            }
        }
        for (pc in pcs) if (pc.ip.isNotEmpty()) runCatching { out += InetAddress.getByName(pc.ip) }
        return out.toList()
    }
}
