import { BleClient, textToDataView, dataViewToText } from '@capacitor-community/bluetooth-le';

// Bilgisayardaki Rust programının GATT servisiyle aynı UUID'ler.
const SVC = '6e7a0001-5b0f-4c3a-9d1e-5f0c0a1b2c3d';
const CMD = '6e7a0002-5b0f-4c3a-9d1e-5f0c0a1b2c3d';
const NOW = '6e7a0003-5b0f-4c3a-9d1e-5f0c0a1b2c3d';

const $ = (id) => document.getElementById(id);
const btns = [...document.querySelectorAll('[data-cmd]')];

let deviceId = null;
let searching = false;
let queue = Promise.resolve();

function setStatus(text, { on = false, busy = false } = {}) {
  $('stxt').textContent = text;
  document.body.classList.toggle('on', on);
  document.body.classList.toggle('busy', busy);
  btns.forEach((b) => (b.disabled = !on));
}
const setErr = (t) => ($('err').textContent = t || '');

function show(view) {
  const [playing, title, artist] = dataViewToText(view).split('\n');
  $('title').textContent = title || '—';
  $('artist').textContent = artist || '';
  $('toggle').classList.toggle('playing', playing === '1');
}

/** Servisi yayınlayan ilk cihazı bulur (seçim penceresi yok). */
function scanForPc(timeoutMs = 12000) {
  return new Promise(async (resolve, reject) => {
    const timer = setTimeout(async () => {
      await BleClient.stopLEScan().catch(() => {});
      reject(new Error('Bilgisayar bulunamadı. Kumanda programı açık mı, Bluetooth açık mı?'));
    }, timeoutMs);
    try {
      await BleClient.requestLEScan({ services: [SVC] }, async (result) => {
        clearTimeout(timer);
        await BleClient.stopLEScan().catch(() => {});
        resolve(result.device.deviceId);
      });
    } catch (e) {
      clearTimeout(timer);
      reject(e);
    }
  });
}

async function connect() {
  if (searching) return;
  searching = true;
  setErr('');
  try {
    // Önce bilinen cihaza doğrudan bağlanmayı dene, olmazsa tara.
    const saved = localStorage.getItem('pcId');
    let id = saved;
    if (id) {
      setStatus('Bağlanıyor…', { busy: true });
      try {
        await BleClient.connect(id, onDisconnect, { timeout: 6000 });
      } catch {
        id = null;
      }
    }
    if (!id) {
      setStatus('Aranıyor…', { busy: true });
      id = await scanForPc();
      setStatus('Bağlanıyor…', { busy: true });
      await BleClient.connect(id, onDisconnect, { timeout: 10000 });
    }
    deviceId = id;
    localStorage.setItem('pcId', id);

    await BleClient.startNotifications(id, SVC, NOW, show);
    show(await BleClient.read(id, SVC, NOW));
    setStatus('Bağlı', { on: true });
  } catch (e) {
    deviceId = null;
    setStatus('Bağlı değil');
    $('title').textContent = 'Bağlantı yok';
    $('artist').textContent = '';
    setErr(e.message || String(e));
  } finally {
    searching = false;
  }
}

function onDisconnect() {
  deviceId = null;
  setStatus('Bağlantı koptu');
  // Bilgisayar programı yeniden açılınca kendiliğinden bağlansın.
  setTimeout(connect, 2000);
}

// Komutları sırayla gönder (GATT aynı anda tek işlem kabul eder).
function send(cmd) {
  queue = queue
    .then(() => deviceId && BleClient.write(deviceId, SVC, CMD, textToDataView(cmd)))
    .catch((e) => setErr(e.message || String(e)));
}

btns.forEach((b) =>
  b.addEventListener('click', () => {
    send(b.dataset.cmd);
    navigator.vibrate?.(15);
  }),
);
$('connect').addEventListener('click', connect);

// Uygulama öne gelince bağlantı yoksa yeniden dene.
document.addEventListener('visibilitychange', () => {
  if (document.visibilityState === 'visible' && !deviceId) connect();
});

(async () => {
  try {
    await BleClient.initialize({ androidNeverForLocation: true });
  } catch (e) {
    setStatus('Bluetooth yok');
    setErr('Bluetooth başlatılamadı: ' + (e.message || e));
    return;
  }
  connect();
})();
