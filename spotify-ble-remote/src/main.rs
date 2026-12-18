#![windows_subsystem = "windows"]
//! Spotify BLE Remote
//!
//! Bu bilgisayarı bir Bluetooth Low Energy (BLE) çevre birimi yapar.
//! Telefondaki Müzik Kumandası uygulaması bağlanıp komut yazar,
//! program da Windows medya oturumu (SMTC) üzerinden Spotify'ı kontrol eder.
//!
//! GATT servisi:
//!   - Komut karakteristiği (write): "toggle", "next", "prev", "volup",
//!     "voldown", "mute", "shuffle"
//!   - Şu an çalan karakteristiği (read + notify): "çalıyor?\nşarkı\nsanatçı"

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::core::{Result, GUID, HSTRING};
use windows::Devices::Bluetooth::BluetoothError;
use windows::Devices::Bluetooth::GenericAttributeProfile::*;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as SessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
};
use windows::Storage::Streams::{DataReader, DataWriter, IBuffer};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

const SERVICE_UUID: GUID = GUID::from_u128(0x6e7a0001_5b0f_4c3a_9d1e_5f0c0a1b2c3d);
const COMMAND_UUID: GUID = GUID::from_u128(0x6e7a0002_5b0f_4c3a_9d1e_5f0c0a1b2c3d);
const NOW_PLAYING_UUID: GUID = GUID::from_u128(0x6e7a0003_5b0f_4c3a_9d1e_5f0c0a1b2c3d);

/// Bildirim paketine sığsın diye (MTU) şu an çalan bilgisini bu kadar bayta kırp.
const MAX_NOW_PLAYING_BYTES: usize = 180;

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "SpotifyBleRemote";

fn main() {
    let arg = std::env::args().nth(1).unwrap_or_default();
    let background = arg == "--background";
    if !background {
        show_console();
    }

    match arg.as_str() {
        "--install" => return install(),
        "--uninstall" => return uninstall(),
        _ => {}
    }

    if !single_instance() {
        println!("Program zaten arka planda çalışıyor; telefondan bağlanabilirsin.");
        pause_if_double_clicked();
        return;
    }

    // Bluetooth kapalıysa ya da adaptör henüz hazır değilse (ör. açılışta) tekrar dene.
    loop {
        if let Err(e) = run() {
            println!("! Başlatılamadı: {e}. Bluetooth açık mı? 10 sn sonra tekrar denenecek.");
        }
        std::thread::sleep(Duration::from_secs(10));
    }
}

/// Windows açılışında arka planda (penceresiz) başlaması için kayıt ekler.
fn install() {
    let exe = std::env::current_exe().expect("exe yolu");
    let data = format!("\"{}\" --background", exe.display());
    let ok = std::process::Command::new("reg")
        .args(["add", RUN_KEY, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", &data, "/f"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        println!("✓ Windows açılışında arka planda başlayacak.");
        let _ = std::process::Command::new(&exe).arg("--background").spawn();
        println!("✓ Şimdi de arka planda başlatıldı. Bu pencereyi kapatabilirsin.");
    } else {
        println!("! Kayıt eklenemedi.");
    }
    pause_if_double_clicked();
}

fn uninstall() {
    let _ = std::process::Command::new("reg")
        .args(["delete", RUN_KEY, "/v", RUN_VALUE, "/f"])
        .status();
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/FI", &format!("PID ne {}", std::process::id()), "/IM", "spotify-ble-remote.exe"])
        .status();
    println!("✓ Otomatik başlatma kaldırıldı ve arka plandaki program durduruldu.");
    pause_if_double_clicked();
}

/// Aynı anda tek kopya çalışsın (otomatik başlayan + elle açılan çakışmasın).
fn single_instance() -> bool {
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;
    unsafe {
        let h = CreateMutexW(None, true, &HSTRING::from("Local\\SpotifyBleRemote"));
        let exists = GetLastError() == ERROR_ALREADY_EXISTS;
        let ok = h.is_ok();
        std::mem::forget(h); // tanıtıcı süreç boyunca açık kalsın
        ok && !exists
    }
}

/// Program pencere alt sisteminde derlenir (arka planda pencere açılmasın).
/// Elle açıldığında ise çıktı görünsün diye konsol bağlar ya da açar.
fn show_console() {
    use windows::Win32::System::Console::{AllocConsole, AttachConsole, ATTACH_PARENT_PROCESS};
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
            let _ = AllocConsole();
            DOUBLE_CLICKED.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

static DOUBLE_CLICKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn pause_if_double_clicked() {
    if DOUBLE_CLICKED.load(std::sync::atomic::Ordering::Relaxed) {
        println!("\nKapatmak için Enter'a bas.");
        let _ = std::io::stdin().read_line(&mut String::new());
    }
}

fn run() -> Result<()> {
    println!("Spotify BLE Remote başlatılıyor...");

    let (tx, rx) = mpsc::channel::<String>();
    let now_playing = Arc::new(Mutex::new(String::from("0\n—\nSpotify bulunamadı")));

    let provider = create_gatt_server(tx, now_playing.clone())?;
    let notify_char = find_characteristic(&provider, NOW_PLAYING_UUID)?;

    let params = GattServiceProviderAdvertisingParameters::new()?;
    params.SetIsConnectable(true)?;
    params.SetIsDiscoverable(true)?;
    provider.StartAdvertisingWithParameters(&params)?;

    // Yayın durumunu bildir.
    std::thread::sleep(Duration::from_millis(500));
    match provider.AdvertisementStatus()? {
        GattServiceProviderAdvertisementStatus::Started
        | GattServiceProviderAdvertisementStatus::StartedWithoutAllAdvertisementData => {
            println!("✓ Bluetooth yayını başladı. Telefondaki Müzik Kumandası uygulamasını açman yeterli.");
        }
        _ => {
            println!(
                "! Bluetooth yayını başlamadı. Bluetooth kapalı olabilir ya da programın eski bir kopyası \
                 açık olabilir (Görev Yöneticisi'nden spotify-ble-remote.exe'yi kapat)."
            );
            return Err(windows::core::Error::from_hresult(windows::core::HRESULT(-1)));
        }
    }
    println!("Çıkmak için bu pencereyi kapat (ya da Ctrl+C).\n");

    run_worker(rx, now_playing, notify_char)
}

/// GATT servisini ve iki karakteristiği oluşturur.
fn create_gatt_server(
    tx: Sender<String>,
    now_playing: Arc<Mutex<String>>,
) -> Result<GattServiceProvider> {
    let result = GattServiceProvider::CreateAsync(SERVICE_UUID)?.join()?;
    if result.Error()? != BluetoothError::Success {
        println!("! GATT servisi oluşturulamadı: {:?}", result.Error()?);
        return Err(windows::core::Error::from_hresult(windows::core::HRESULT(-1)));
    }
    let provider = result.ServiceProvider()?;
    let service = provider.Service()?;

    // --- Komut karakteristiği ---
    let cmd_params = GattLocalCharacteristicParameters::new()?;
    cmd_params.SetCharacteristicProperties(
        GattCharacteristicProperties::Write | GattCharacteristicProperties::WriteWithoutResponse,
    )?;
    cmd_params.SetWriteProtectionLevel(GattProtectionLevel::Plain)?;
    cmd_params.SetUserDescription(&HSTRING::from("Komut"))?;
    let cmd_char = service
        .CreateCharacteristicAsync(COMMAND_UUID, &cmd_params)?
        .join()?
        .Characteristic()?;

    cmd_char.WriteRequested(&TypedEventHandler::new(
        move |_, args: windows_core::Ref<GattWriteRequestedEventArgs>| {
            let args = args.ok()?;
            let deferral = args.GetDeferral()?;
            let request = args.GetRequestAsync()?.join()?;
            let bytes = read_buffer(&request.Value()?)?;
            if request.Option()? == GattWriteOption::WriteWithResponse {
                request.Respond()?;
            }
            deferral.Complete()?;
            let cmd = String::from_utf8_lossy(&bytes).trim().to_lowercase();
            let _ = tx.send(cmd);
            Ok(())
        },
    ))?;

    // --- Şu an çalan karakteristiği ---
    let np_params = GattLocalCharacteristicParameters::new()?;
    np_params.SetCharacteristicProperties(
        GattCharacteristicProperties::Read | GattCharacteristicProperties::Notify,
    )?;
    np_params.SetReadProtectionLevel(GattProtectionLevel::Plain)?;
    np_params.SetUserDescription(&HSTRING::from("Şu an çalan"))?;
    let np_char = service
        .CreateCharacteristicAsync(NOW_PLAYING_UUID, &np_params)?
        .join()?
        .Characteristic()?;

    np_char.ReadRequested(&TypedEventHandler::new(
        move |_, args: windows_core::Ref<GattReadRequestedEventArgs>| {
            let args = args.ok()?;
            let deferral = args.GetDeferral()?;
            let request = args.GetRequestAsync()?.join()?;
            let value = now_playing.lock().unwrap().clone();
            request.RespondWithValue(&make_buffer(value.as_bytes())?)?;
            deferral.Complete()?;
            Ok(())
        },
    ))?;

    np_char.SubscribedClientsChanged(&TypedEventHandler::new(
        |sender: windows_core::Ref<GattLocalCharacteristic>, _| {
            if let Ok(c) = sender.ok() {
                let n = c.SubscribedClients().and_then(|v| v.Size()).unwrap_or(0);
                println!("Bağlı telefon sayısı: {n}");
            }
            Ok(())
        },
    ))?;

    Ok(provider)
}

fn find_characteristic(provider: &GattServiceProvider, uuid: GUID) -> Result<GattLocalCharacteristic> {
    for c in provider.Service()?.Characteristics()? {
        if c.Uuid()? == uuid {
            return Ok(c);
        }
    }
    Err(windows::core::Error::from_hresult(windows::core::HRESULT(-1)))
}

/// Komutları işler ve saniyede bir Spotify durumunu kontrol edip değişince bildirir.
fn run_worker(
    rx: Receiver<String>,
    now_playing: Arc<Mutex<String>>,
    notify_char: GattLocalCharacteristic,
) -> Result<()> {
    let manager = SessionManager::RequestAsync()?.join()?;
    let mut last_sent = String::new();

    loop {
        match rx.recv_timeout(Duration::from_millis(800)) {
            Ok(cmd) => {
                println!("Komut: {cmd}");
                if let Err(e) = handle_command(&manager, &cmd) {
                    eprintln!("  hata: {e}");
                }
                // Değişikliğin yansıması için kısa bir bekleme.
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }

        let state = current_state(&manager).unwrap_or_else(|_| "0\n—\nSpotify bulunamadı".into());
        if state != last_sent {
            *now_playing.lock().unwrap() = state.clone();
            if let Ok(buf) = make_buffer(state.as_bytes()) {
                let _ = notify_char.NotifyValueAsync(&buf);
            }
            println!("♪ {}", state.replace('\n', " | "));
            last_sent = state;
        }
    }
}

fn handle_command(manager: &SessionManager, cmd: &str) -> Result<()> {
    let session = spotify_session(manager);
    match (cmd, &session) {
        ("toggle", Some(s)) => { s.TryTogglePlayPauseAsync()?.join()?; }
        ("next", Some(s)) => { s.TrySkipNextAsync()?.join()?; }
        ("prev", Some(s)) => { s.TrySkipPreviousAsync()?.join()?; }
        ("shuffle", Some(s)) => {
            let on = s
                .GetPlaybackInfo()?
                .IsShuffleActive()
                .and_then(|v| v.Value())
                .unwrap_or(false);
            s.TryChangeShuffleActiveAsync(!on)?.join()?;
        }
        // Spotify oturumu yoksa medya tuşlarına düş.
        ("toggle", None) => press_key(VK_MEDIA_PLAY_PAUSE),
        ("next", None) => press_key(VK_MEDIA_NEXT_TRACK),
        ("prev", None) => press_key(VK_MEDIA_PREV_TRACK),
        // Ses: sistem sesi (SMTC ses kontrolü sunmuyor).
        ("volup", _) => { press_key(VK_VOLUME_UP); press_key(VK_VOLUME_UP); }
        ("voldown", _) => { press_key(VK_VOLUME_DOWN); press_key(VK_VOLUME_DOWN); }
        ("mute", _) => press_key(VK_VOLUME_MUTE),
        _ => println!("  bilinmeyen komut"),
    }
    Ok(())
}

fn spotify_session(manager: &SessionManager) -> Option<Session> {
    let sessions = manager.GetSessions().ok()?;
    sessions.into_iter().find(|s| {
        s.SourceAppUserModelId()
            .map(|id| String::from_utf16_lossy(&id).to_lowercase().contains("spotify"))
            .unwrap_or(false)
    })
}

/// "1\nŞarkı\nSanatçı" biçiminde durum metni (1 = çalıyor).
fn current_state(manager: &SessionManager) -> Result<String> {
    let Some(s) = spotify_session(manager) else {
        return Ok("0\n—\nSpotify bulunamadı".into());
    };
    let playing = s.GetPlaybackInfo()?.PlaybackStatus()? == PlaybackStatus::Playing;
    let props = s.TryGetMediaPropertiesAsync()?.join()?;
    let title = String::from_utf16_lossy(&props.Title()?);
    let artist = String::from_utf16_lossy(&props.Artist()?);
    let text = format!("{}\n{}\n{}", playing as u8, title, artist);
    Ok(truncate_utf8(&text, MAX_NOW_PLAYING_BYTES))
}

fn truncate_utf8(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn press_key(vk: VIRTUAL_KEY) {
    let mk = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    };
    let inputs = [mk(KEYBD_EVENT_FLAGS(0)), mk(KEYEVENTF_KEYUP)];
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

fn read_buffer(buf: &IBuffer) -> Result<Vec<u8>> {
    let reader = DataReader::FromBuffer(buf)?;
    let mut bytes = vec![0u8; reader.UnconsumedBufferLength()? as usize];
    reader.ReadBytes(&mut bytes)?;
    Ok(bytes)
}

fn make_buffer(bytes: &[u8]) -> Result<IBuffer> {
    let writer = DataWriter::new()?;
    writer.WriteBytes(bytes)?;
    writer.DetachBuffer()
}
