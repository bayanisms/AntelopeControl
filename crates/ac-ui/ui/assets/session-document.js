/* Local decoded observations only. No transport, control intents, live-state
 * assignment or restore operation. Shared by the UI and CLI-only tests. */
(function(root, factory) {
  const api = factory();
  if (typeof module === 'object' && module.exports) module.exports = api;
  else root.SessionDocument = api;
})(typeof window === 'undefined' ? globalThis : window, function() {
  'use strict';
  const MAX_BYTES = 262144, MAX_CHANGES = 200;
  const DOMAINS = ['mixers','routing_banks','stereo_links','reverb_config','reverb_returns',
    'reverb_sends','mic_emulations','trim_configs','panning_law','feature_mask',
    'afx_strips','afx_addressed','afx_bulk_unverified','afx_available','afx_remaining_featured','afx_configs'];
  const ROOT_KEYS = ['format','version','name','saved_at','safety','source','observed','read_errors'];
  const plain = value => value !== null && typeof value === 'object' && !Array.isArray(value);
  const copy = value => JSON.parse(JSON.stringify(value));
  const bytes = text => new TextEncoder().encode(text).length;
  const labels = () => typeof module === 'object' ? module.require('./routing-labels.js') : globalThis.RoutingLabels;
  function require(condition, message) { if (!condition) throw new Error(message); }
  function epoch(value) {
    if (typeof value === 'number') { require(Number.isSafeInteger(value) && value >= 0, 'Unsafe device epoch'); value = String(value); }
    require(typeof value === 'string' && /^(0|[1-9][0-9]{0,19})$/.test(value) && BigInt(value) <= 18446744073709551615n, 'Invalid device epoch');
    return value;
  }
  function tree(value, depth=0, budget={nodes:0}) {
    require(depth <= 16 && ++budget.nodes <= 32768, 'Session structure exceeds budget');
    if (value === null || typeof value === 'boolean') return;
    if (typeof value === 'number') { require(Number.isFinite(value), 'Nonfinite session number'); return; }
    if (typeof value === 'string') { require(value.length <= 4096, 'Session string too long'); return; }
    require(plain(value) || Array.isArray(value), 'Invalid session value');
    const keys = Object.keys(value);
    require(keys.length <= 4096, 'Too many session records');
    for (const key of keys) {
      require(key.length <= 128 && !['__proto__','constructor','prototype'].includes(key), 'Invalid session key');
      tree(value[key], depth+1, budget);
    }
  }
  function exactKeys(value, keys, label) {
    require(plain(value) && Object.keys(value).every(key => keys.includes(key)) && keys.every(key => Object.hasOwn(value,key)), `Invalid ${label} fields`);
  }
  function validate(doc) {
    tree(doc);
    exactKeys(doc, ROOT_KEYS, 'session');
    require(doc.format === 'antelopecontrol.observation' && doc.version === 1 && doc.safety === 'observation_only', 'Unsupported session format or version');
    require(typeof doc.name === 'string' && doc.name.trim().length > 0 && doc.name.length <= 120, 'Session name must be 1–120 characters');
    require(typeof doc.saved_at === 'string' && Number.isFinite(Date.parse(doc.saved_at)) && new Date(doc.saved_at).toISOString() === doc.saved_at, 'Invalid session date');
    exactKeys(doc.source, ['device','device_epoch','transport_mode','fixture_origin'], 'session source');
    require(epoch(doc.source.device_epoch) === doc.source.device_epoch && doc.source.device_epoch !== '0', 'Session requires an exact nonzero epoch');
    exactKeys(doc.source.device, ['serial','product','usage_page','usage','interface_number'], 'device identity');
    require(['serial','product'].every(key => typeof doc.source.device[key] === 'string' && doc.source.device[key].length > 0 && doc.source.device[key].length <= 200), 'Invalid device identity');
    require(['usage_page','usage','interface_number'].every(key => Number.isInteger(doc.source.device[key])), 'Invalid device interface');
    require(['read_only','fake_transport','live_write','device_control','encode_only'].includes(doc.source.transport_mode), 'Invalid observation transport');
    require(doc.source.fixture_origin === null || typeof doc.source.fixture_origin === 'string', 'Invalid fixture provenance');
    require(plain(doc.observed) && Object.keys(doc.observed).length > 0 && Object.keys(doc.observed).every(key=>[...DOMAINS,'cyclic','routing_labels'].includes(key)), 'Invalid observation domains');
    if(Object.hasOwn(doc.observed,'routing_labels')) labels().validateValues(doc.observed.routing_labels);
    require(plain(doc.read_errors) && Object.values(doc.read_errors).every(v=>typeof v === 'string'), 'Invalid read errors');
    require(bytes(JSON.stringify(doc)) <= MAX_BYTES, 'Session exceeds 256 KiB');
    return doc;
  }
  function capture(snapshot, name, now=new Date()) {
    tree(snapshot);
    require(plain(snapshot) && snapshot.connected === true, 'Connect a device before capturing its observed state');
    const token = epoch(snapshot.device_epoch);
    require(token !== '0', 'No active device observation');
    const observed = {}, read = snapshot.read_hydration;
    let errors = {}, fixture = null;
    if (plain(read) && epoch(read.device_epoch) === token) {
      for (const key of DOMAINS) {
        const value = read[key];
        if (value !== null && value !== undefined && (!plain(value) || Object.keys(value).length)) observed[key] = copy(value);
      }
      errors = copy(read.errors || {});
      fixture = read.fixture_origin || null;
    }
    if (snapshot.hydrated_domains?.includes('main_status_0x73') && plain(snapshot.decoded_0x73)) observed.cyclic = copy(snapshot.decoded_0x73);
    if(Object.hasOwn(snapshot,'routing_labels')) observed.routing_labels = copy(labels().validateValues(snapshot.routing_labels));
    if(typeof snapshot.local_read_errors?.routing_labels === 'string') errors.routing_labels = snapshot.local_read_errors.routing_labels;
    return validate({format:'antelopecontrol.observation',version:1,name:name.trim(),saved_at:now.toISOString(),safety:'observation_only',
      source:{device:copy(snapshot.device),device_epoch:token,transport_mode:snapshot.transport_mode,fixture_origin:fixture},observed,read_errors:errors});
  }
  function parse(text) {
    require(typeof text === 'string' && bytes(text) <= MAX_BYTES, 'Session exceeds 256 KiB');
    return validate(JSON.parse(text));
  }
  function serialize(doc) { const text = JSON.stringify(validate(doc),null,2)+'\n'; require(bytes(text)<=MAX_BYTES,'Session exceeds 256 KiB'); return text; }
  function compare(saved, current) {
    validate(saved); validate(current);
    const result = {same_device:Object.keys(saved.source.device).every(key=>saved.source.device[key]===current.source.device[key]),
      saved_is_fixture:saved.source.fixture_origin !== null || saved.source.transport_mode==='fake_transport', current_is_fixture:current.source.fixture_origin !== null || current.source.transport_mode==='fake_transport',
      compared_domains:[],unavailable_domains:[],changes:[],total_changes:0,truncated:false};
    const preview = value => value === undefined ? 'Unavailable' : JSON.stringify(value).slice(0,512);
    function add(path, before, after, kind) {
      result.total_changes++;
      if (result.changes.length < MAX_CHANGES) result.changes.push({path,kind,before:preview(before),after:preview(after)});
      else result.truncated = true;
    }
    const pointer = key => String(key).replace(/~/g,'~0').replace(/\//g,'~1');
    function walk(a,b,path) {
      if (Object.is(a,b)) return;
      if (a === undefined || b === undefined) { add(path,a,b,a===undefined?'unavailable_saved':'unavailable_current'); return; }
      if ((plain(a) && plain(b)) || (Array.isArray(a) && Array.isArray(b))) {
        for (const key of [...new Set([...Object.keys(a),...Object.keys(b)])].sort()) walk(a[key],b[key],`${path}/${pointer(key)}`);
      } else add(path,a,b,'different');
    }
    for (const key of [...new Set([...Object.keys(saved.observed),...Object.keys(current.observed)])].sort()) {
      if (!Object.hasOwn(saved.observed,key) || !Object.hasOwn(current.observed,key)) result.unavailable_domains.push(key);
      else { result.compared_domains.push(key); walk(saved.observed[key],current.observed[key],`/${key}`); }
    }
    return result;
  }
  return {MAX_BYTES,MAX_CHANGES,capture,parse,serialize,validate,compare};
});
