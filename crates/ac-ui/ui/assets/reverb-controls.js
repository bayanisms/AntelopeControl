/* Auraverb preset compatibility and bounded, confirmed changes. */
(function(root,factory){const common=typeof module==='object';const api=factory(common?require('./session-workflows.js'):root.SessionWorkflows,common?require('./session-document.js'):root.SessionDocument,common?require('./reverb-catalog.js'):root.ReverbCatalog,common?require('./session-catalog.js'):root.SessionCatalog);if(common)module.exports=api;else root.ReverbControls=api;})(typeof window==='object'?window:globalThis,function(S,D,C,SC){
 'use strict';const MAX_MS=120000,MAX_OPS=24,copy=S.clone,same=(a,b)=>S.canonical(a)===S.canonical(b),assert=(v,m)=>{if(!v)throw Error(m);},fields=C.controls.map(c=>c.field),keys=(v,allowed)=>assert(v&&typeof v==='object'&&!Array.isArray(v)&&Object.keys(v).every(k=>allowed.includes(k)),'Unsupported Auraverb field');
 const integer=(v,min,max,label)=>{assert(Number.isInteger(v)&&v>=min&&v<=max,`Invalid ${label}`);return v;},bool=(v,label)=>{assert([0,1,false,true].includes(v),`Invalid ${label}`);return Boolean(v);};
 function validateConfig(row){assert(row?.mixer_id===0&&row.density===100,'Auraverb requires mixer 1 and stock density 100');for(const c of C.controls)integer(row[c.field],c.minimum,c.maximum,c.field);bool(row.on,'reverb enable');return row;}
 function validateReturn(row){assert(Number.isInteger(row?.level)&&((row.level>=0&&row.level<=90)||row.level===96),'Return attenuation must be 0..90 or the retained value 96');bool(row.mute,'return mute');return row;}
 function validateSend(row){integer(row?.level,0,96,'send attenuation');integer(row.pan,2,62,'send pan');bool(row.mute,'send mute');bool(row.solo,'send solo');return row;}
 function decode(doc){
  S.bounded(doc);assert(doc&&typeof doc==='object'&&!Array.isArray(doc),'Expected an Auraverb preset');let d=copy(doc);
  assert(d.TYPE===undefined||d.TYPE==='AURAVERB','Wrong preset type');const v=d.VERSION??d.version??1;assert([1,2,3].includes(v),'Unsupported Auraverb preset version');
  if(v!==3||d.TYPE!=='AURAVERB'){
   if(Object.hasOwn(d,'dry/wet')){for(const key of ['out_peak_left','out_peak_right','in_peak_left','in_peak_right','on'])delete d[key];for(const [old,key]of [['early reflections','early_ref_gain'],['later reflections','late_ref_delay'],['reverb envelopement','richness'],['reverb time','reverb_time'],['room size','room_size'],['dry/wet','reverb_level']]){assert(Object.hasOwn(d,old),'Incomplete legacy Auraverb preset');d[key]=d[old];delete d[old];}}
   delete d.version;d.TYPE='AURAVERB';d.VERSION=3;
  }
  keys(d,['TYPE','VERSION',...fields]);assert(Object.keys(d).length===10&&d.TYPE==='AURAVERB'&&d.VERSION===3,'Incomplete Auraverb preset');
  for(const c of C.controls)integer(d[c.field],c.minimum,c.maximum,c.field);return d;
 }
 function parse(text){assert(typeof text==='string'&&new TextEncoder().encode(text).length<=65536,'Auraverb preset exceeds 64 KiB');return decode(JSON.parse(text));}
 function serialize(doc){return JSON.stringify(decode(doc),null,2)+'\n';}
 function encode(snapshot){const row=snapshot.read_hydration?.reverb_config;assert(row,'Current reverb unavailable');return decode({TYPE:'AURAVERB',VERSION:3,...Object.fromEntries(fields.map(k=>[k,row[k]]))});}
 function preset(doc){const d=decode(doc);return {config:Object.fromEntries(fields.map(k=>[k,d[k]]))};}
 function match(config){return C.factory.find(p=>fields.every(k=>config?.[k]===p.document[k]))?.name||'Custom';}
 function view(s){const r=s.read_hydration;return copy({config:r.reverb_config,returns:r.reverb_returns,sends:r.reverb_sends,routes:{9:r.routing_banks?.[9],10:r.routing_banks?.[10]}});}
 function prepare(snapshot,proposal){
  S.ready(snapshot);S.bounded(proposal);keys(proposal,['config','sends','returns']);const doc=D.capture(snapshot,'Auraverb changes'),r=doc.observed;
  assert(r.reverb_config&&r.reverb_returns?.length===4&&r.reverb_sends?.length===33,'Complete current Auraverb readbacks required');
  if(proposal.config){keys(proposal.config,[...fields,'on']);Object.assign(r.reverb_config,proposal.config);validateConfig(r.reverb_config);r.reverb_config.on=Number(bool(r.reverb_config.on,'reverb enable'));}
  if(proposal.sends){for(const [index,patch]of Object.entries(proposal.sends)){const ch=integer(Number(index),1,16,'send channel');assert(String(ch)===index,'Invalid send index');keys(patch,['level','pan']);Object.assign(r.reverb_sends[ch],patch);validateSend(r.reverb_sends[ch]);}}
  if(proposal.returns){for(const [index,patch]of Object.entries(proposal.returns)){const ch=integer(Number(index),0,3,'return channel');assert(String(ch)===index,'Invalid return index');keys(patch,['level','mute']);Object.assign(r.reverb_returns[ch],patch);validateReturn(r.reverb_returns[ch]);r.reverb_returns[ch].mute=bool(r.reverb_returns[ch].mute,'return mute');}}
  const session=S.prepare(doc,snapshot,['reverb']);assert(session.operations.length<=MAX_OPS,'Auraverb operation budget exceeded');const expected=view(snapshot);Object.assign(expected,{config:copy(r.reverb_config),returns:copy(r.reverb_returns),sends:copy(r.reverb_sends)});
  return {version:1,device_epoch:snapshot.device_epoch,device:copy(snapshot.device),proposal:copy(proposal),before:view(snapshot),expected,session};
 }
 async function execute(plan,transport,options={}){
  S.bounded({...plan,session:null});D.validate(plan.session?.saved);S.bounded(plan.session.operations);assert(typeof plan.session.review_key==='string'&&plan.session.review_key.length<=65536,'Auraverb preview exceeds budget');plan=copy(plan);assert(plan.version===1,'Unsupported Auraverb plan');const initial=await transport.snapshot();S.ready(initial,plan.device_epoch,S.canonical(plan.device));const fresh=prepare(initial,plan.proposal);assert(same(fresh.before,plan.before)&&same(fresh.expected,plan.expected)&&fresh.session.review_key===plan.session.review_key&&same(fresh.session.operations,plan.session.operations)&&same(fresh.session.categories,plan.session.categories),'Auraverb changed since preview; review again');
  let expected=copy(plan.before);const deadline=Date.now()+MAX_MS;
  const check=s=>{S.ready(s,plan.device_epoch,S.canonical(plan.device));assert(same(view(s),expected),'Auraverb or its source routing changed; review saved recovery');return s;};
  const guarded={...transport,snapshot:async()=>check(await transport.snapshot()),control:async(intent,epoch)=>{
   check(await transport.snapshot());const result=await transport.control(intent,epoch);assert(result.transmitted&&result.state_committed&&result.device_epoch===epoch,'Unconfirmed Auraverb write');
   if(intent.type==='set_reverb_config'){const {type,...row}=intent;expected.config={...row,on:Number(row.on)};}
   else if(intent.type==='set_reverb_return')expected.returns[intent.mixer_id]={level:intent.level,mute:intent.muted};
   else if(intent.type==='set_reverb_send')expected.sends[intent.channel]={level:intent.level,pan:intent.pan,mute:intent.muted,solo:intent.soloed};
   else throw Error('Unexpected Auraverb command');
   check(await transport.snapshot());return result;
  }};
  const result=await S.execute(fresh.session,guarded,{...options,cancelled:()=>Date.now()>=deadline||options.cancelled?.()});assert(same(view(await transport.snapshot()),plan.expected),'Auraverb final state differs; review saved recovery');return result;
 }
 function label(field,value){const unknown=()=>`Unrecognized value ${value}`;if(field==='reverb_level'){const text=C.displays.gain.find(v=>v.raw===value)?.text;return text===undefined?unknown():text+' dB';}if(field==='send'){const text=C.displays.send.find(v=>v.raw===value)?.text;return text===undefined?unknown():text+' dB';}if(field==='return')return Number.isInteger(value)&&((value>=0&&value<=90)||value===96)?(value===0?'0':`−${value}`)+' dB':unknown();if(field==='pan')return Number.isInteger(value)&&value>=2&&value<=62?(value===32?'C':(value<32?'L':'R')+Math.abs(value-32)):unknown();return String(value);}

 function sendLabel(snapshot,ch){integer(ch,1,16,'send');const logical=ch<=4?`AFX input ${ch}`:`Monitor input ${ch}`,bank=ch<=4?9:10,index=ch-1,row=snapshot.read_hydration.routing_banks?.[bank]?.[index],group=SC.routing.source_groups[row?.in_periph_id],source=group?.channels[row?.in_chann];return logical+' · '+(source?`${group.group_name} ${row.in_chann+1}`:'Source unavailable');}
 return {fields,catalog:C,validateConfig,validateReturn,validateSend,decode,parse,serialize,encode,preset,match,view,prepare,execute,label,sendLabel,MAX_MS,MAX_OPS};
});
