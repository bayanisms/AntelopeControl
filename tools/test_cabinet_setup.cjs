'use strict';
// Runs the production optional-setup UI with a memory-only native transport.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const source = fs.readFileSync(require('node:path').join(__dirname, '../crates/ac-ui/ui/assets/cabinet-setup.js'), 'utf8');

async function main() {
  let elements = {cabinetDataStatus: {}}, progress, settle, reject, available = false, mode = 'download';
  const calls = [];
  const window = {
    __TAURI__: {
      core: {invoke: async name => {
        calls.push(name);
        if (name === 'cabinet_data_status') return {available, message: available ? 'Ready' : 'Optional'};
        if (name === 'download_cabinet_data') return new Promise((yes, no) => {
          settle = () => {available = true; yes({available, message: 'Ready'});}; reject = no;
        });
        if (name === 'import_cabinet_data') {
          if (mode === 'error') throw Error('Unsupported data');
          available = true; return {available, message: 'Imported'};
        }
        throw Error('Unexpected RPC: ' + name);
      }},
      event: {listen: async (name, callback) => {
        assert.equal(name, 'ac-cabinet-download-progress'); progress = callback;
        return () => {progress = null;};
      }}
    },
    showModal(options) {
      elements = {cabinetDataStatus: elements.cabinetDataStatus};
      for (const id of ['cabinetImportStatus', 'cabinetDownload', 'cabinetImport']) elements[id] = {};
      options.onMount();
    },
    closeModal() {elements = {cabinetDataStatus: elements.cabinetDataStatus};}
  };
  const document = {getElementById: id => elements[id], addEventListener() {}};
  vm.runInNewContext(source, {window, document});
  await window.CabinetSetup.open();
  assert.deepEqual(calls, ['cabinet_data_status'], 'Opening setup cannot start a download');
  const downloading = elements.cabinetDownload.onclick();
  await new Promise(setImmediate);
  assert.equal(elements.cabinetDownload.disabled, true);
  await elements.cabinetImport.onclick();
  assert.equal(calls.filter(n => n === 'import_cabinet_data').length, 0, 'Import cannot race download');
  window.closeModal();
  await window.CabinetSetup.open();
  assert.equal(elements.cabinetDownload.disabled, true, 'Reopening joins the existing operation');
  progress({payload: {phase: 'downloading', downloaded: 1048576, total: 2097152}});
  assert.match(elements.cabinetImportStatus.textContent, /1.0 MiB \/ 2.0 MiB/);
  settle(); await downloading;
  assert.equal(elements.cabinetDataStatus.textContent, 'Ready');
  assert.equal(elements.cabinetImport.disabled, false, 'The reopened dialog recovers its buttons');
  assert.equal(progress, null, 'Progress listeners are released');
  available = false;
  await window.CabinetSetup.open();
  const failed = elements.cabinetDownload.onclick();
  await new Promise(setImmediate);
  reject(Error('Offline')); await failed;
  assert.match(elements.cabinetImportStatus.textContent, /Offline/);
  assert.equal(elements.cabinetDownload.disabled, false, 'Failed downloads can be retried');
  mode = 'error'; await elements.cabinetImport.onclick();
  assert.match(elements.cabinetImportStatus.textContent, /Unsupported/);
  mode = 'import'; await elements.cabinetImport.onclick();
  assert.equal(window.CabinetSetup.available, true);
  assert.ok(calls.every(name => ['cabinet_data_status', 'download_cabinet_data', 'import_cabinet_data'].includes(name)));
  console.log('Cabinet setup: explicit opt-in, progress, reopen, retry, import, and no hardware calls passed');
}
main().catch(error => {console.error(error); process.exitCode = 1;});
