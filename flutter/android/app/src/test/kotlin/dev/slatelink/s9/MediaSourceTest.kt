package dev.slatelink.s9

import java.net.InetAddress

fun main() {
    var peer = "192.168.100.187"
    val stream = MediaSource { peer }
    val desktop = InetAddress.getByName(peer)
    val laptop = InetAddress.getByName("192.168.100.38")
    check(stream.accepts(desktop))
    check(!stream.accepts(laptop))
    peer = "192.168.100.38"
    check(!stream.accepts(desktop))
    check(stream.accepts(laptop))
    peer = ""
    check(!stream.accepts(laptop))
}
