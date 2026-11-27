/* Optional model data. Discovery, download and import never touch hardware. */
(() => {
  'use strict';
  const invoke = (...args) => window.__TAURI__.core.invoke(...args);
  const get = id => document.getElementById(id);
  let available = null, downloading = false, importing = false, notice = '';
  function status(message) {
    notice = message;
    if (get('cabinetImportStatus')) get('cabinetImportStatus').textContent = message;
    if (get('cabinetDownload')) get('cabinetDownload').disabled = downloading || importing || available === true;
    if (get('cabinetImport')) get('cabinetImport').disabled = downloading || importing;
  }
  function paint(value) {
    available = value.available;
    if (get('cabinetDataStatus')) get('cabinetDataStatus').textContent = available ? 'Ready' : 'Optional · model data not installed';
    if (!downloading && !importing) status(value.message);
    return value;
  }
  async function download() {
    if (downloading || importing) return;
    downloading = true;
    status('Connecting to Antelope…');
    let unlisten;
    try {
      unlisten = await window.__TAURI__.event.listen('ac-cabinet-download-progress', event => {
        const p = event.payload, done = (p.downloaded / 1048576).toFixed(1);
        status(p.phase === 'extracting' ? 'Download verified. Extracting cabinet model data…' :
          p.phase === 'ready' ? 'Cabinet models are ready.' : p.phase === 'connecting' ? 'Connecting to Antelope…' :
          `Downloading from Antelope: ${done} MiB${p.total ? ' / ' + (p.total / 1048576).toFixed(1) + ' MiB' : ''}`);
      });
      const value = paint(await invoke('download_cabinet_data'));
      status(value.message);
    } catch (error) { status(String(error?.message || error)); }
    finally { unlisten?.(); downloading = false; status(notice); }
  }
  async function importFile() {
    if (downloading || importing) return;
    importing = true;
    status('Choose your cabinet data file or downloaded panel archive…');
    try { const value = paint(await invoke('import_cabinet_data')); status(value.message); }
    catch (error) { status(String(error?.message || error)); }
    finally { importing = false; status(notice); }
  }
  async function open() {
    paint(await invoke('cabinet_data_status'));
    window.showModal({title:'Cabinet models',localOnly:true,keepOpen:true,primary:'Done',
      body:'<p>Optional: enable the original cabinet models. Preamps, routing and mixers work without this data. Changing the sample rate with loaded cabinets also needs model data.</p><p>Download the Discrete 4 panel 1.9.22 package directly from Antelope (327 MiB). Only the cabinet model data is kept. No factory application is installed or run, and no device identifier or account credentials are sent. You can also import a downloaded panel .tar.bz2 archive or CabLibMac.dylib file.</p><p id="cabinetImportStatus" role="status"></p><button class="mini" id="cabinetDownload">Download from Antelope</button> <button class="mini" id="cabinetImport">Import local file…</button>',
      onPrimary:() => window.closeModal(), onMount:() => {
        get('cabinetDownload').onclick = download;
        get('cabinetImport').onclick = importFile;
        status(notice);
      }});
  }
  window.CabinetSetup = {open, get available() { return available; }};
  document.addEventListener('DOMContentLoaded', () => {
    if (window.__TAURI__?.core?.invoke) invoke('cabinet_data_status').then(paint).catch(() => {});
  }, {once:true});
})();
