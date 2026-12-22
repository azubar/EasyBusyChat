//! Real WebView2 probe of what voice calls need, on the component's own page (no network, no
//! account): sound without a user gesture, a WebRTC audio connection, camera and location
//! refused, and the microphone prompt answered by the person running it.
//! Usage: call_media <absolute test data directory> [--hidden]. Without a sound card run it with
//! WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--use-fake-device-for-media-stream.
use easy_busy_chat_ipc_protocol::auth_profile::AuthProfile;
use tauri::Manager;

const SCRIPT: &str = r#"(async () => {
  const report = text => window.__TAURI__.core.invoke('on_webview_message', { payload: text });
  const outcome = async (name, run) => {
    try { await report(name + ': ' + await run()); } catch (e) { await report(name + ': ' + (e.name || e)); }
  };
  await outcome('autoplay', async () => {
    const samples = new Uint8Array(44 + 8000).fill(128);
    samples.set([82,73,70,70,100,31,0,0,87,65,86,69,102,109,116,32,16,0,0,0,1,0,1,0,64,31,0,0,64,31,0,0,1,0,8,0,100,97,116,97,64,31,0,0]);
    const audio = new Audio('data:audio/wav;base64,' + btoa(String.fromCharCode(...samples)));
    await audio.play();
    return 'played';
  });
  const context = new AudioContext();
  await outcome('audio context', async () => { await context.resume(); return context.state; });
  await outcome('webrtc', () => new Promise((resolve, reject) => {
    const a = new RTCPeerConnection(), b = new RTCPeerConnection();
    a.onicecandidate = e => e.candidate && b.addIceCandidate(e.candidate);
    b.onicecandidate = e => e.candidate && a.addIceCandidate(e.candidate);
    b.ontrack = e => { const audio = new Audio(); audio.srcObject = e.streams[0]; audio.play().catch(reject); };
    a.onconnectionstatechange = () => a.connectionState === 'connected' && resolve('connected');
    setTimeout(() => reject(new Error('timeout: ' + a.connectionState)), 10000);
    const target = context.createMediaStreamDestination();
    target.stream.getTracks().forEach(track => a.addTrack(track, target.stream));
    a.createOffer().then(o => a.setLocalDescription(o)).then(() => b.setRemoteDescription(a.localDescription))
      .then(() => b.createAnswer()).then(o => b.setLocalDescription(o)).then(() => a.setRemoteDescription(b.localDescription)).catch(reject);
  }));
  await outcome('camera', async () => { await navigator.mediaDevices.getUserMedia({ video: true }); return 'granted'; });
  await outcome('location', () => new Promise(resolve =>
    navigator.geolocation.getCurrentPosition(() => resolve('granted'), e => resolve('refused, code ' + e.code))));
  await report('microphone before: ' + (await navigator.permissions.query({ name: 'microphone' })).state);
  await outcome('microphone', async () => {
    const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
    return stream.getAudioTracks()[0].readyState;
  });
  await report('microphone after: ' + (await navigator.permissions.query({ name: 'microphone' })).state);
  await report('done');
})();"#;

#[tauri::command]
fn on_webview_message(app: tauri::AppHandle, payload: String) {
    // The page's own host events are JSON objects.
    if payload.starts_with('{') {
        return;
    }
    println!("{payload}");
    if payload == "done" {
        app.exit(0);
    }
}

#[tauri::command]
fn get_config() -> Option<serde_json::Value> {
    None
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let root =
        std::path::PathBuf::from(args.get(1).expect("absolute test data directory required"));
    assert!(root.is_absolute());
    let hidden = args.iter().any(|arg| arg == "--hidden");
    std::env::remove_var("WEBVIEW2_USER_DATA_FOLDER");
    let mut context = tauri::generate_context!();
    let profile = AuthProfile::for_context("https://api.example", "company", "synthetic-calls");
    easy_busy_chat_ui::profile::configure_windows(context.config_mut(), &profile, &root).unwrap();
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![on_webview_message, get_config])
        .setup(move |app| {
            let mut config = app.config().app.windows[0].clone();
            config.visible = !hidden;
            let window = easy_busy_chat_ui::profile::build_window(app, &config)?;
            easy_busy_chat_ui::media::attach(&window)?;
            let app = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(3));
                app.get_webview_window("main")
                    .unwrap()
                    .eval(SCRIPT)
                    .unwrap();
                std::thread::sleep(std::time::Duration::from_secs(60));
                eprintln!("FAIL: call media probe timed out (microphone prompt not answered?)");
                std::process::exit(1);
            });
            Ok(())
        })
        .run(context)
        .expect("Cannot run the call media probe");
}
