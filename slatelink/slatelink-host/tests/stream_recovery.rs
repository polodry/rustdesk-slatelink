use slatelink_host::retransmit::RtpRetransmit;
use std::{net::UdpSocket, thread, time::Duration};

#[test]
fn a_late_video_retry_does_not_send_obsolete_data_ahead_of_fresh_packets() {
    let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
    receiver.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let video = RtpRetransmit::new(receiver.local_addr().unwrap()).unwrap();
    let mut packet = [0u8; 32];
    packet[3] = 1;
    video.insert(1, &packet);
    thread::sleep(Duration::from_millis(250));
    packet[3] = 2;
    video.insert(2, &packet);
    video.retransmit(1, 3);
    let mut data = [0u8; 32];
    receiver.recv(&mut data).unwrap();
    assert_eq!(data[3], 2);
}
