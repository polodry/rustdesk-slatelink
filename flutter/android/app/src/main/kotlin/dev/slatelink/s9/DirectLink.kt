package dev.slatelink.s9

import android.annotation.SuppressLint
import android.content.Context
import android.net.wifi.p2p.WifiP2pConfig
import android.net.wifi.p2p.WifiP2pGroup
import android.net.wifi.p2p.WifiP2pManager
import android.os.Looper
import android.util.Log

/**
 * Router-free link: the tablet hosts a Wi-Fi Direct group (its own 5 GHz network) and the
 * laptop joins it like any Wi-Fi network. The tablet keeps its normal Wi-Fi at the same time.
 * (The laptop's Intel card can't host on 5 GHz itself, but it may join on any channel.)
 * The group owner (tablet) is always 192.168.49.1; the laptop gets 192.168.49.x by DHCP.
 */
class DirectLink(context: Context) {
    private val appContext = context.applicationContext
    data class Info(val name: String, val passphrase: String, val frequencyMhz: Int)

    private val manager = appContext.getSystemService(WifiP2pManager::class.java)
    private val channel: WifiP2pManager.Channel? =
        manager?.initialize(appContext, Looper.getMainLooper(), null)
    private val prefs = appContext.getSharedPreferences("slatelink", Context.MODE_PRIVATE)
    @Volatile private var stopped = false
    /** A start() is between its removeGroup and createGroup's result (main thread only). While
     *  it is, stop() leaves the cleanup to it: closing the channel first would orphan the group
     *  being created (the network stayed up with nothing using it). */
    private var starting = false

    private fun passphrase(): String {
        prefs.getString("direct_psk", null)?.let { return it }
        val chars = "abcdefghjkmnpqrstuvwxyzABCDEFGHJKMNPQRSTUVWXYZ23456789"
        val rnd = java.security.SecureRandom()
        val psk = (1..12).map { chars[rnd.nextInt(chars.length)] }.joinToString("")
        prefs.edit().putString("direct_psk", psk).apply()
        return psk
    }

    @SuppressLint("MissingPermission") // caller checks NEARBY_WIFI_DEVICES
    fun start(onReady: (Info) -> Unit, onError: (String) -> Unit) {
        val wifi = appContext.getSystemService(android.net.wifi.WifiManager::class.java)
        if (wifi?.isWifiEnabled == false) {
            return onError("turn Wi-Fi on first (it doesn't need to be connected to a network)")
        }
        val m = manager ?: return onError("Wi-Fi Direct not supported")
        val ch = channel ?: return onError("Wi-Fi Direct not available")
        // Same channel as the tablet's current Wi-Fi: one radio, so a second channel would make
        // it hop back and forth (lag, choppy audio). Not on Wi-Fi: any 5 GHz channel.
        @Suppress("DEPRECATION")
        val staFreq = wifi?.connectionInfo?.frequency ?: -1
        val builder = WifiP2pConfig.Builder()
            .setNetworkName(NAME)
            .setPassphrase(passphrase())
            .enablePersistentMode(false)
        if (staFreq >= 4900) {
            builder.setGroupOperatingFrequency(staFreq)
        } else {
            builder.setGroupOperatingBand(WifiP2pConfig.GROUP_OWNER_BAND_5GHZ)
        }
        // Home Wi-Fi on 2.4 GHz: still put the link on 5 GHz. The tablet's chip runs 2.4 and 5 GHz
        // at the same time (dual-band), so there is no channel hopping, and 2.4 GHz is too slow
        // and crowded for the video.
        Log.i(TAG, "Creating direct link on ${if (staFreq >= 4900) "$staFreq MHz (same as Wi-Fi)" else "5 GHz"}")
        val config = builder.build()
        // Drop any previous group first (creating while one exists fails with BUSY).
        starting = true
        m.removeGroup(ch, object : WifiP2pManager.ActionListener {
            override fun onSuccess() = create()
            override fun onFailure(reason: Int) = create()
            private fun create() {
                if (stopped) {
                    starting = false
                    ch.close()
                    return
                }
                m.createGroup(ch, config, object : WifiP2pManager.ActionListener {
                    override fun onSuccess() {
                        starting = false
                        // stop() ran while the group was being created: take it down again.
                        if (stopped) removeAndClose(m, ch) else waitForGroup(m, ch, 0, onReady, onError)
                    }
                    override fun onFailure(reason: Int) {
                        starting = false
                        if (stopped) ch.close() else onError("could not create the network (${reasonText(reason)})")
                    }
                })
            }
        })
    }

    @SuppressLint("MissingPermission")
    private fun waitForGroup(
        m: WifiP2pManager, ch: WifiP2pManager.Channel, attempt: Int,
        onReady: (Info) -> Unit, onError: (String) -> Unit,
    ) {
        if (stopped) return
        m.requestGroupInfo(ch) { group: WifiP2pGroup? ->
            if (stopped) return@requestGroupInfo
            if (group != null && group.isGroupOwner) {
                val info = Info(group.networkName, group.passphrase ?: passphrase(), group.frequency)
                Log.i(TAG, "Direct link up: ${info.name} @ ${info.frequencyMhz} MHz")
                onReady(info)
            } else if (attempt < 20) {
                android.os.Handler(Looper.getMainLooper()).postDelayed(
                    { waitForGroup(m, ch, attempt + 1, onReady, onError) }, 250
                )
            } else {
                onError("network did not come up")
            }
        }
    }

    fun stop() {
        stopped = true
        if (starting) return // the start in flight takes its group down and closes the channel
        val m = manager ?: return
        val ch = channel ?: return
        removeAndClose(m, ch)
    }

    private fun removeAndClose(m: WifiP2pManager, ch: WifiP2pManager.Channel) {
        m.removeGroup(ch, object : WifiP2pManager.ActionListener {
            override fun onSuccess() = ch.close()
            override fun onFailure(reason: Int) = ch.close()
        })
    }

    private fun reasonText(reason: Int) = when (reason) {
        WifiP2pManager.P2P_UNSUPPORTED -> "unsupported"
        WifiP2pManager.BUSY -> "busy, try again"
        else -> "error $reason"
    }

    companion object {
        const val TAG = "SlateLinkDirect"
        const val NAME = SlateLinkConst.DIRECT_SSID
    }
}
