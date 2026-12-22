package dev.slatelink.s9

import java.net.InetAddress

/** One per receiver. A previous PC can keep sending throughout its disconnect grace period. */
internal class MediaSource(private val selectedIp: () -> String) {
    private var lastIp = ""
    private var lastAddress: InetAddress? = null

    fun accepts(address: InetAddress): Boolean {
        val ip = selectedIp()
        if (ip.isBlank()) return false
        if (ip == lastIp && address == lastAddress) return true
        if (address.hostAddress != ip) return false
        lastIp = ip
        lastAddress = address
        return true
    }
}
