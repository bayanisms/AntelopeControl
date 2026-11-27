/* Local session activity and file-library contracts. No transport or controls. */
(function(root,factory){
 const api=factory(typeof module==='object'?require('./session-document.js'):root.SessionDocument,typeof module==='object'?require('./session-workflows.js'):root.SessionWorkflows,typeof module==='object'?require('./session-catalog.js'):root.SessionCatalog);
 if(typeof module==='object')module.exports=api;else root.SessionActivity=api;
})(typeof window==='object'?window:globalThis,function(D,W,C){
 'use strict';
 const assert=(v,m)=>{if(!v)throw Error(m);},copy=W.clone,same=(a,b)=>W.canonical(a)===W.canonical(b),plain=v=>v!==null&&typeof v==='object'&&!Array.isArray(v);
 const bytes=v=>new TextEncoder().encode(typeof v==='string'?v:JSON.stringify(v)).length;
 function serial(v){assert(typeof v==='string'&&/^[A-Za-z0-9_-]{1,80}$/.test(v)&&v!=='unknown','A known interface serial is required');return v;}
 function epoch(v){assert(typeof v==='string'&&/^(0|[1-9][0-9]{0,19})$/.test(v)&&BigInt(v)<=18446744073709551615n,'An exact connection epoch is required');return v;}
 function activeEpoch(v){epoch(v);assert(v!=='0','An active connection epoch is required');return v;}
 function keys(v,list,label){assert(plain(v)&&Object.keys(v).length===list.length&&Object.keys(v).every(k=>list.includes(k)),`Invalid ${label} fields`);}
 function name(v){assert(typeof v==='string'&&v.trim().length>0&&v.length<=120,'Session name must be 1–120 characters');return v;}
 function date(v){assert(typeof v==='string'&&Number.isFinite(Date.parse(v))&&new Date(v).toISOString()===v,'Invalid saved-session date');return v;}
 function path(v){assert(typeof v==='string'&&v.startsWith('/')&&!v.endsWith('/')&&!v.includes('\0')&&bytes(v)<=4096&&!v.split('/').some(p=>p==='.'||p==='..'),'An absolute session-file path is required');return v;}
 function validateLast(value,deviceSerial){
  serial(deviceSerial);keys(value,['observation','stock_document','name','saved_at'],'last-session');
  D.validate(value.observation);assert(value.observation.source.device.serial===deviceSerial,'Last session belongs to a different interface');
  name(value.name);date(value.saved_at);assert(value.observation.name===value.name&&value.observation.saved_at===value.saved_at,'Last-session metadata does not match its observation');
  if(value.stock_document===null)assert(typeof value.observation.read_errors.stock_export==='string'&&value.observation.read_errors.stock_export.trim().length>0,'Unavailable stock export must have an explicit error');
  else{W.validateStock(value.stock_document);assert(bytes(value.stock_document)<=D.MAX_BYTES,'Stock session exceeds 256 KiB');}
  assert(bytes(value)<=700000,'Last-session checkpoint is too large');return copy(value);
 }
 function validateLibrary(value,deviceSerial){
  serial(deviceSerial);keys(value,['version','device_serial','revision','last_session','recent'],'session-library');
  assert(value.version===1&&value.device_serial===deviceSerial,'Session library belongs to a different interface');epoch(value.revision);
  if(value.last_session!==null)validateLast(value.last_session,deviceSerial);
  assert(Array.isArray(value.recent)&&value.recent.length<=32,'Recent-session history exceeds 32 files');const seen=new Set();
  for(const item of value.recent){keys(item,['path','name'],'recent-session');path(item.path);assert(typeof item.name==='string'&&item.name.length>0&&bytes(item.name)<=512&&item.name===item.path.split('/').at(-1),'Invalid recent-session name');assert(!seen.has(item.path),'Duplicate recent-session path');seen.add(item.path);}
  assert(value.revision!=='0'||(value.last_session===null&&value.recent.length===0),'Invalid zero-revision session library');
  assert(bytes(value)<=700000,'Session library exceeds its size limit');return copy(value);
 }
 function createClient(transport,{timeoutMs=5000}={}){
  const request=(method,args)=>{assert(typeof transport?.[method]==='function','Native session library is unavailable');return new Promise((resolve,reject)=>{const timer=setTimeout(()=>reject(Error('Session library timed out; the save may still finish, so reopen Sessions to check what was stored')),timeoutMs);Promise.resolve().then(()=>transport[method](...args)).then(value=>{clearTimeout(timer);resolve(value);},error=>{clearTimeout(timer);reject(error);});});};
  return {
   async load(deviceSerial){serial(deviceSerial);return validateLibrary(await request('load',[deviceSerial]),deviceSerial);},
   async saveLast(before,value){
    const deviceSerial=serial(before?.device_serial),previous=validateLibrary(before,deviceSerial),desired=validateLast(value,deviceSerial);
    const result=validateLibrary(await request('saveLast',[deviceSerial,copy(previous.last_session),copy(desired)]),deviceSerial);
    assert(same(result.last_session,desired)&&BigInt(result.revision)>=BigInt(previous.revision)&&(BigInt(result.revision)>BigInt(previous.revision)||same(previous.last_session,desired)),'Last-session save was not confirmed');return result;
   },
   async remember(deviceSerial,file){serial(deviceSerial);path(file);const result=validateLibrary(await request('remember',[deviceSerial,file]),deviceSerial);assert(result.recent.some(v=>v.path===file),'Recent-session registration was not confirmed');return result;},
   async readRecent(deviceSerial,file){
    serial(deviceSerial);path(file);const result=await request('readRecent',[deviceSerial,file]);keys(result,['path','name','document'],'recent-session document');assert(result.path===file&&result.name===file.split('/').at(-1)&&bytes(result.name)<=512,'Recent-session identity changed');
    W.validate(result.document);assert(bytes(result.document)<=D.MAX_BYTES,'Recent session exceeds 256 KiB');if(result.document.format)assert(result.document.source.device.serial===deviceSerial,'Recent session belongs to a different interface');return copy(result);
   }
  };
 }

 // Only persisted controls belong here. Meter values, lock/USB status, raw
 // framing, capabilities, resources and readback authority are deliberately
 // absent. AFX parameters join through live IDs but are compared at their
 // logical strip/slot, so allocator churn alone is not a session change.
 function project(doc){
  D.validate(doc);const d=doc.observed,c=d.cyclic,result={},missing=[];
  const flags=new Set(['mute','solo','dim_on','phase_inv','phantom','hpf','zero_cross','on','ch_swap']);
  const fields=(value,allowed,required=allowed,label='control')=>{
   if(!plain(value)){missing.push(label);return undefined;}
   const out={};for(const key of allowed){const v=value[key];if(flags.has(key)){if(typeof v==='boolean'||v===0||v===1)out[key]=Boolean(v);else if(required.includes(key))missing.push(label+'/'+key);}else if(typeof v==='boolean'||typeof v==='string'||(typeof v==='number'&&Number.isFinite(v)))out[key]=v;else if(required.includes(key))missing.push(label+'/'+key);}return out;
  };
  const array=(value,count,fn,label)=>{
   if(!Array.isArray(value)||value.length!==count){missing.push(label);return undefined;}
   return value.map((v,i)=>fn(v,i));
  };
  if(plain(c)){
   result.cyclic=fields(c,['sync_source','brightness','monitor_trim','freq_left','freq_right','level','mute_left','mute_right'],undefined,'cyclic');
   if(c.sync_source===0){if(typeof c.base_index==='number')result.cyclic.base_index=c.base_index;else missing.push('cyclic/base_index');}
   result.cyclic.preamps=array(c.preamps,4,(row,i)=>fields(row,['type','phase_inv','phantom','hpf','zero_cross'],['type','phase_inv','phantom'],'cyclic/preamps/'+i),'cyclic/preamps');
   for(const [key,count]of [['preamp_gains',4],['adat_gains',8],['spdif_gains',2]])result.cyclic[key]=array(c[key],count,(v,i)=>{if(typeof v==='number'&&Number.isFinite(v))return v;missing.push('cyclic/'+key+'/'+i);return undefined;},'cyclic/'+key);
   if(Array.isArray(c.volumes)&&c.volumes.length>=6)result.cyclic.volumes=c.volumes.slice(0,6).map((v,i)=>fields(v,i<5?['volume','mute','dim_on']:['volume','mute'],undefined,'cyclic/volumes/'+i));else missing.push('cyclic/volumes');
   // The meter-bank source is a view setting the console rotates for live
   // metering, so it never makes a session dirty.
  }else missing.push('cyclic');
  result.mixers={};for(let bank=0;bank<4;bank++){const rows=d.mixers?.[bank];const projected=array(rows,33,(v,i)=>fields(v,i?['level','pan','mute','solo']:['level'],undefined,`mixers/${bank}/${i}`),'mixers/'+bank);if(projected)result.mixers[bank]=projected;}
  result.routing_banks={};for(const group of C.routing.destination_groups){const bank=group.wire_index,rows=d.routing_banks?.[bank];if(Array.isArray(rows)&&rows.length===64)result.routing_banks[bank]=rows.slice(0,group.channels.length).map((v,i)=>fields(v,['in_periph_id','in_chann'],undefined,`routing_banks/${bank}/${i}`));else missing.push('routing_banks/'+bank);}
  result.stereo_links={};for(const [family,count]of [['preamps',2],['mixer',64],['afx',18]]){const rows=array(d.stereo_links?.[family],count,(v,i)=>{if(typeof v==='boolean'||v===0||v===1)return Boolean(v);missing.push('stereo_links/'+family+'/'+i);return undefined;},'stereo_links/'+family);if(rows)result.stereo_links[family]=rows;}
  if(d.routing_labels){const labels=typeof module==='object'?require('./routing-labels.js'):globalThis.RoutingLabels;result.routing_labels=labels.expanded(d.routing_labels);}
  else if(doc.read_errors.routing_labels)missing.push('routing_labels');
  result.reverb_config=fields(d.reverb_config,['room_size','color','predelay','density','early_ref_gain','late_ref_delay','richness','reverb_time','reverb_level','on'],undefined,'reverb_config');
  result.reverb_returns=array(d.reverb_returns,4,(v,i)=>fields(v,['level','mute'],undefined,'reverb_returns/'+i),'reverb_returns');
  if(Array.isArray(d.reverb_sends)&&d.reverb_sends.length>=17)result.reverb_sends=d.reverb_sends.slice(1,17).map((v,i)=>fields(v,['level','pan','mute','solo'],undefined,'reverb_sends/'+(i+1)));else missing.push('reverb_sends');
  result.mic_emulations=array(d.mic_emulations,4,(v,i)=>fields(v,['target','emu_model','ch_swap','pattern'],undefined,'mic_emulations/'+i),'mic_emulations');
  const trim=d.trim_configs?.find(v=>v.trim_id===1);if(trim){result.line_out_trims=fields(trim,['control'],undefined,'line_out_trims');result.line_out_trims.levels=array(trim.levels,4,(v,i)=>fields(v,['whole','fract'],undefined,'line_out_trims/'+i),'line_out_trims/levels');}else missing.push('line_out_trims');
  if(typeof d.panning_law==='number'&&Number.isFinite(d.panning_law))result.panning_law=d.panning_law;else missing.push('panning_law');
  result.afx_strips={};for(let strip=0;strip<36;strip++){
   const slots=d.afx_strips?.[strip];if(!Array.isArray(slots)||slots.length!==4){missing.push('afx_strips/'+strip);continue;}
   result.afx_strips[strip]=slots.map((slot,index)=>{
    const label=`afx_strips/${strip}/${index}`;if(!Number.isInteger(slot?.type_id)||slot.type_id<0||slot.type_id>255){missing.push(label);return undefined;}
    const row={type_id:slot.type_id};if(slot.type_id===0)return row;
    const meta=C.metadata[slot.type_id],raw=d.afx_configs?.[`${slot.type_id}#${slot.inst}`];
    if(!meta||!plain(raw)){missing.push(label+'/parameters');return row;}
    const parameters={};if([0,1].includes(raw.enabled))parameters.enabled=raw.enabled;else missing.push(label+'/enabled');
    const names=meta.fields.map(v=>v[0]).filter(v=>v!=='strip_id');
    if(slot.type_id===1)parameters.biquads=array(raw.biquads,5,(v,i)=>fields(v,names,undefined,label+'/biquads/'+i),label+'/biquads');else Object.assign(parameters,fields(raw,names,undefined,label+'/parameters'));
    row.parameters={[slot.type_id]:parameters};return row;
   });
  }
  const leaves=new Map();
  function flatten(value,pointer){
   if(value===undefined||value===null)return;
   if(Array.isArray(value)){leaves.set(pointer+'/$length',value.length);value.forEach((v,i)=>flatten(v,pointer+'/'+i));}
   else if(plain(value))for(const key of Object.keys(value).sort())flatten(value[key],pointer+'/'+key);
   else leaves.set(pointer,value);
  }
  flatten(result,'');return {value:result,leaves,missing:[...new Set(missing)]};
 }
 function relevant(pointer,current){
  const parameter=/^(\/afx_strips\/\d+\/\d+)\/parameters\/(\d+)(?:\/|$)/.exec(pointer);
  if(parameter){const type=current.get(parameter[1]+'/type_id');if(type!==undefined&&type!==Number(parameter[2]))return false;}
  if(pointer==='/cyclic/base_index'){const source=current.get('/cyclic/sync_source');if(source!==undefined&&source!==0)return false;}
  return true;
 }
 function readbackRevision(value){
  if(typeof value==='number'){assert(Number.isSafeInteger(value)&&value>=0,'Unsafe confirmed-control revision');value=String(value);}
  return BigInt(epoch(value));
 }
 function cyclicExpected(record){
  const f=record.fields||{},command=record.command,out=[];
  const number=value=>{assert(typeof value==='number'&&Number.isFinite(value),'Incomplete confirmed cyclic control');return value;};
  const flag=value=>{assert(value===0||value===1||typeof value==='boolean','Incomplete confirmed cyclic flag');return Boolean(value);};
  const index=(value,max)=>{assert(Number.isInteger(value)&&value>=0&&value<max,'Invalid confirmed cyclic address');return value;};
  const add=(pointer,value)=>out.push({pointer,value});
  switch(command){
   case 'set_pre_gain':add(`/preamp_gains/${index(f.id,4)}`,number(f.gain));break;
   case 'set_adat_gain':add(`/adat_gains/${index(f.id,8)}`,number(f.gain));break;
   case 'set_spdif_gain':add(`/spdif_gains/${index(f.id,2)}`,number(f.gain));break;
   case 'set_pre_type':add(`/preamps/${index(f.id,4)}/type`,number(f.pretype));break;
   case 'set_pre_phantom':add(`/preamps/${index(f.id,4)}/phantom`,flag(f.phantom));break;
   case 'set_pre_phase_inv':add(`/preamps/${index(f.id,4)}/phase_inv`,flag(f.phase_inv));break;
   case 'set_mic_emulation':{
    // Loading stock mic emulation requires Mic mode and enables 48V. The
    // native worker consumes an additional cyclic frame after the mic GET,
    // but that frame reaches the shared snapshot through another forwarder.
    // Direct mic SETs address one preamp; Duo/Quadro propagation uses separate
    // records, so this receipt cannot establish any linked partner's state.
    const channel=index(f.preamp_ch,4);index(f.target,5);
    if(f.target>0){add(`/preamps/${channel}/type`,0);add(`/preamps/${channel}/phantom`,true);}
    break;
   }
   case 'set_volume':add(`/volumes/${index(f.id,6)}/volume`,number(f.volume));break;
   case 'set_mute':add(`/volumes/${index(f.id,6)}/mute`,flag(f.mute));break;
   // Stock dim peripheral order is HP1–4, Monitor; cyclic volume order is
   // Monitor, HP1–4. Receipts preserve the peripheral address from the wire.
   case 'set_dim':add(`/volumes/${[1,2,3,4,0][index(f.periph_id,5)]}/dim_on`,flag(f.dim));break;
   case 'set_brightness':add('/brightness',number(f.brightness));break;
   case 'set_samp_rate':add('/base_index',number(f.srate_idx));break;
   case 'set_sync_source':add('/sync_source',number(f.src_index));break;
   case 'set_sine_gen':for(const key of ['freq_left','freq_right','level'])add('/'+key,number(f[key]));for(const key of ['mute_left','mute_right'])add('/'+key,flag(f[key]));break;
   case 'set_trim_config':if(f.trim_id===0)add('/monitor_trim',number(f.level?.[0]?.[0]));break;
   case 'set_power':add('/power_on',flag(f.power));break;
   default:return null;
  }
  return out;
 }
 function cyclicValue(doc,pointer,expected){
  let value=doc.observed.cyclic;for(const key of pointer.slice(1).split('/'))value=value?.[key];
  if(typeof expected==='boolean'&&(value===0||value===1||typeof value==='boolean'))return Boolean(value);
  return value;
 }
 function observeConfirmedControls(c,snapshot,doc){
  const records=[];
  for(const [key,record]of Object.entries(snapshot.control_readbacks||{})){
   if(record?.device_epoch!==c.epoch)continue;
   const expected=cyclicExpected(record);if(expected===null)continue;
   records.push({key,revision:readbackRevision(record.readback_revision),expected});
  }
  records.sort((a,b)=>a.revision<b.revision?-1:a.revision>b.revision?1:a.key.localeCompare(b.key));
  if(!c.receiptsSeeded){for(const row of records)c.receipts.set(row.key,row.revision);c.receiptsSeeded=true;}
  else for(const row of records){
   const previous=c.receipts.get(row.key);if(previous!==undefined&&row.revision<=previous)continue;c.receipts.set(row.key,row.revision);
   for(const item of row.expected){const old=c.pending.get(item.pointer);if(!old||row.revision>=old.revision)c.pending.set(item.pointer,{...item,revision:row.revision});}
  }
  for(const [pointer,item]of c.pending)if(same(cyclicValue(doc,pointer,item.value),item.value))c.pending.delete(pointer);
 }
 function retainObserved(c,doc,complete){
  if(!c.last||complete){c.last=copy(doc);c.retained=new Set();return;}
  if(c.last.source.device_epoch!==doc.source.device_epoch){
   // Never combine observations from different opaque device sessions.
   if(project(doc).leaves.size>project(c.last).leaves.size){c.last=copy(doc);c.retained=new Set();}
   return;
  }
  const merged=copy(doc),retained=new Set(c.retained),previous=c.last.observed;
  for(const [domain,value]of Object.entries(previous)){
   if(!Object.hasOwn(merged.observed,domain)){merged.observed[domain]=copy(value);retained.add(domain);continue;}
   for(const marker of retained)if(marker===domain||marker.startsWith(domain+'/'))retained.delete(marker);
   if(plain(value)&&plain(merged.observed[domain])){
    const incoming=merged.observed[domain];merged.observed[domain]={...copy(value),...incoming};
    for(const key of Object.keys(value))if(!Object.hasOwn(incoming,key))retained.add(domain+'/'+key);
   }
  }
  try{D.validate(merged);c.last=merged;c.retained=retained;}catch(error){
   // The bounded observation format cannot grow with every historical object.
   // Preserve one valid observation, and disclose the earlier snapshot use.
   c.retained.add('observation_budget');
  }
 }
 function createModel(){
  let context=null;
  const fresh=(deviceSerial,deviceEpoch)=>({serial:deviceSerial,epoch:deviceEpoch,name:'',baseline:new Map(),changed:new Set(),current:new Map(),latest:null,last:null,retained:new Set(),receipts:new Map(),receiptsSeeded:false,pending:new Map(),connected:false,complete:false,missing:[],revision:0});
  function bind(deviceSerial,deviceEpoch){
   serial(deviceSerial);activeEpoch(deviceEpoch);
   if(!context||context.serial!==deviceSerial)context=fresh(deviceSerial,deviceEpoch);
   else if(context.epoch!==deviceEpoch){context.epoch=deviceEpoch;context.current=new Map();context.latest=null;context.connected=false;context.complete=false;context.missing=[];context.receipts=new Map();context.receiptsSeeded=false;context.pending=new Map();context.revision++;}
   return state();
  }
  function state(){
   if(!context)return {device_serial:null,device_epoch:null,connected:false,available:false,dirty:null,unknown:true,pending_controls:0,name:'',label:'',last_observation_epoch:null,revision:0};
   const c=context,available=c.connected&&c.latest!==null&&c.current.size>0,unobserved=[...c.baseline.keys()].filter(k=>relevant(k,c.current)&&!c.current.has(k));
   const unknown=!available||!c.complete||c.missing.length>0||unobserved.length>0||c.pending.size>0;
   const dirty=c.changed.size>0||c.pending.size>0?true:unknown?null:false;
   return {device_serial:c.serial,device_epoch:c.epoch,connected:c.connected,available,dirty,unknown,pending_controls:c.pending.size,name:c.name,label:c.name||(dirty===true?'*':''),last_observation_epoch:c.last?.source.device_epoch||null,revision:c.revision};
  }
  function unavailable(){if(context){context.connected=false;context.latest=null;context.current=new Map();context.complete=false;context.missing=[];context.revision++;}return state();}
  function observe(snapshot){
   if(snapshot?.connected!==true)return unavailable();
   const deviceSerial=serial(snapshot.device?.serial),deviceEpoch=activeEpoch(snapshot.device_epoch);if(!context)bind(deviceSerial,deviceEpoch);
   assert(context.serial===deviceSerial&&context.epoch===deviceEpoch,'Observation belongs to a different interface or connection');
   const c=context,doc=D.capture(snapshot,c.name||'Scene 1'),p=project(doc);
   observeConfirmedControls(c,snapshot,doc);
   c.connected=true;c.complete=snapshot.read_hydration?.progress?.phase==='ready';c.latest=copy(doc);c.current=p.leaves;c.missing=p.missing;
   for(const [key,value]of p.leaves){if(!c.baseline.has(key))c.baseline.set(key,value);if(same(c.baseline.get(key),value))c.changed.delete(key);else c.changed.add(key);}
   for(const key of c.changed)if(!relevant(key,c.current))c.changed.delete(key);
   retainObserved(c,doc,!state().unknown);c.revision++;return state();
  }
  function mark(doc,activeName){
   D.validate(doc);if(!context||!state().available||state().unknown||doc.source.device.serial!==context.serial||doc.source.device_epoch!==context.epoch)return false;
   const p=project(doc);if(p.missing.length||p.leaves.size!==context.current.size||[...context.current].some(([key,value])=>!p.leaves.has(key)||!same(p.leaves.get(key),value)))return false;
   context.baseline=new Map(context.current);context.changed.clear();context.name=name(activeName||doc.name);context.revision++;return true;
  }
  function checkpoint(activeName,now=new Date(),{lastKnown=false}={}){
   assert(context,'No interface observation is available for recovery');const c=context;assert(c.pending.size===0,'Confirmed controls are still reaching the observed snapshot; retry recovery');
   const current=state().available?c.latest:null,source=lastKnown?(c.last||current):current;assert(source,'No current observation is available for recovery');
   const savedName=name(activeName||c.name||'Last observed setup'),savedAt=date(now instanceof Date?now.toISOString():now),observation=copy(source);observation.name=savedName;observation.saved_at=savedAt;
   if(!current||source.source.device_epoch!==c.epoch)observation.read_errors.recovery_snapshot='This is the last observed setup from an unavailable or previous connection. Review it against current state before recall.';
   else if(state().unknown)observation.read_errors.recovery_snapshot='Some controls were unavailable. This checkpoint preserves observations only; review retained or missing state before recall.';
   if(lastKnown)for(const domain of c.retained)observation.read_errors['recovery_retained_'+domain.replace(/[^A-Za-z0-9_-]/g,'_').slice(0,100)]=`Previously observed ${domain} from this connection was retained because the current snapshot did not include it. Review it before recall.`;
   let stockDocument=null;try{stockDocument=W.toStock(observation).document;delete observation.read_errors.stock_export;}catch(error){observation.read_errors.stock_export=String(error.message||error).slice(0,4000);}
   return validateLast({observation,stock_document:stockDocument,name:savedName,saved_at:savedAt},c.serial);
  }
  return {bind,observe,unavailable,state,markSaved:mark,markRecalled:mark,checkpoint};
 }
 return {createModel,createClient,validateLibrary,validateLast,project};
});
