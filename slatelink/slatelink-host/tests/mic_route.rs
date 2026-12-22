use slatelink_host::mic::{run_mic, MicConfig, SOURCE_NAME};
use std::{env, fs, os::unix::fs::PermissionsExt, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    net::TcpStream,
    time::{sleep, timeout},
};

#[tokio::test]
async fn tablet_audio_temporarily_becomes_the_default() {
    // This integration test has a dedicated process. Isolate both audio executables.
    let dir = env::temp_dir().join(format!("rustlink-mic-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let source = dir.join("source");
    fs::write(&source, "builtin").unwrap();
    for (name, script) in [
        (
            "pactl",
            r#"#!/bin/sh
case "$1" in
get-default-source) /bin/cat "$SOURCE";;
set-default-source) printf %s "$2" > "$SOURCE";;
load-module) echo 42;;
esac
"#,
        ),
        ("gst-launch-1.0", "#!/bin/sh\nexec /bin/cat >/dev/null\n"),
    ] {
        let path = dir.join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    env::set_var("SOURCE", &source);
    env::set_var("PATH", &dir);
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (stop, rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(run_mic(
        MicConfig {
            port,
            transport_usb: true,
            tablet_ip: None,
        },
        rx,
    ));
    let mut socket = timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(s) = TcpStream::connect(("127.0.0.1", port)).await {
                break s;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fs::read_to_string(&source).unwrap(), "builtin");
    socket.write_all(b"SLM1\x00\x00").await.unwrap();
    sleep(Duration::from_millis(450)).await;
    let during = fs::read_to_string(&source).unwrap();
    drop(socket);
    sleep(Duration::from_millis(200)).await;
    let after = fs::read_to_string(&source).unwrap();
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(during, SOURCE_NAME);
    assert_eq!(after, "builtin");
}
