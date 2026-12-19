package dev.slatelink.s9

/**
 * Values shared with the PC side. They must match slatelink-panel/slatelink_common.py and the
 * host; the host test `shared_constants_match` checks this file against the Python one.
 */
object SlateLinkConst {
    const val VIDEO_PORT = 7420
    const val INPUT_PORT = 7421
    const val AUDIO_PORT = 7422
    const val CONTROL_PORT = 7423   // PC agent control connection (TCP)
    const val BEACON_PORT = 7424    // PC agent discovery beacons (UDP broadcast)
    const val MIC_PORT = 7428       // tablet microphone -> PC (USB: TCP via adb reverse; Wi-Fi: UDP)
    const val DIRECT_SSID = "DIRECT-SL-SlateLink"
    /** Wi-Fi Direct group subnet (the tablet, as group owner, is .1). */
    const val DIRECT_PREFIX = "192.168.49."
}
