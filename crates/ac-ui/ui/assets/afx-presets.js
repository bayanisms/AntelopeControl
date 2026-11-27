/* Stock .afx JSON conversion and bounded, verified chain replacement. */
(function(root,factory){const api=factory(typeof module==='object'?require('./session-workflows.js'):root.SessionWorkflows,typeof module==='object'?require('./session-catalog.js'):root.SessionCatalog,typeof module==='object'?require('./afx-availability.js'):root.AfxAvailability,typeof module==='object'?require('./afx-ownership.js'):root.AfxOwnership);if(typeof module==='object')module.exports=api;else root.AfxPresets=api;})(typeof window==='object'?window:globalThis,function(S,C,V,O){
 'use strict';
 const assert=(v,m)=>{if(!v)throw new Error(m);},copy=S.clone,equal=(a,b)=>S.canonical(a)===S.canonical(b);
 const names=new Map();for(const e of C.effects)for(const n of [e.class_name,e.display_name])names.set(n,e);
 function eqValues(v,i){
  assert(Number.isInteger(i)&&i>=0&&i<5,'Invalid ClearQ band');
  const ranges={freq:[[20,800],[20,800],[125,8000],[400,20000],[400,20000]][i],gain:[-2400,1200],qual:i===0||i===4?[0,1000]:[50,1800]};
  return Object.fromEntries(Object.entries(ranges).map(([n,[lo,hi]])=>{assert(Number.isInteger(v[n]),`Invalid ClearQ ${n}`);return[n,Math.max(lo,Math.min(hi,v[n]))];}));
 }
 function decodeEqBand(v,i){const out=eqValues(v,i);assert(Number.isInteger(v.ftype),'Invalid ClearQ filter');const f=Math.max(0,Math.min(i===0||i===4?3:2,v.ftype));out.ftype=i===0?(f===3?4:0):i===4?(f===3?3:1):2;if((i===0||i===4)&&f===3)out.gain=0;return out;}
 function encodeEqBand(v,i){const out=eqValues(v,i),f=v.ftype;assert(i===0?[0,4].includes(f):i===4?[1,3].includes(f):f===2,'ClearQ filter shape is unavailable in this stock preset band; save a full session instead');out.ftype=(i===0&&f===4)||(i===4&&f===3)?3:out.gain>0?1:out.gain<0?2:0;return out;}
 function values(type_id,config){const meta=C.metadata[type_id];assert(meta,'Effect parameter reader not supported');return Object.fromEntries(meta.fields.map(([n,k,lo,hi])=>{let v=config[n];if(lo<0&&['uint8','ubyte'].includes(k)&&v>127)v-=256;assert((k==='float'?Number.isFinite(v):Number.isInteger(v))&&v>=lo&&v<=hi,`Invalid ${meta.stem}.${n}`);return[n,k==='float'?Math.fround(v):v];}));}
 function decode(document){
  S.bounded(document);assert(['1.1.0','antelopecontrol.afx-chain/1'].includes(document?.VERSION)&&Array.isArray(document.effects)&&document.effects.length<=4,'Expected a stock 1.1.0 .afx chain with at most four effects');
  assert(document.linked===undefined||document.linked===null||typeof document.linked==='boolean','Invalid preset link state');
  if(document.VERSION==='antelopecontrol.afx-chain/1')return document.effects.map(e=>{const identity=C.effects.find(v=>v.type_id===e.type_id);assert(identity&&[0,1].includes(e.enabled),'Invalid native AFX effect');let config;if(e.type_id===1){assert(e.config?.biquads?.length===5,'Five native ClearQ bands required');config={biquads:e.config.biquads.map((b,i)=>{const v=values(1,{...b,strip_id:i});delete v.strip_id;return v;})};}else config=values(e.type_id,e.config);return{type_id:e.type_id,config,enabled:e.enabled,name:identity.class_name};});
  return document.effects.map(effect=>{
   const identity=names.get(effect.name),type_id=identity?.type_id,meta=C.metadata[type_id];assert(meta,`${effect.name}: no verified parameter reader`);
   const state=effect.state;assert(state&&typeof state==='object','Missing effect state');let config,bp;
   if(type_id===1){assert(Array.isArray(state.strips)&&state.strips.length===5,'ClearQ requires five bands');config={biquads:state.strips.map((v,i)=>{const x=values(1,{...v,strip_id:i});delete x.strip_id;return decodeEqBand(x,i);})};bp=state.bp;}
   else if(type_id===2){const {bypass,link,...raw}=state;config=values(2,{...raw,ctrl:0,linked:Number(Boolean(link))});bp=bypass;}
   else if(type_id===3||type_id===4){config=values(type_id,state);bp=state.bp;}
   else {const raw=state.state;assert(raw&&typeof raw==='object','Missing stock effect parameters');config=values(type_id,{...raw,...(Object.hasOwn(raw,'effect_linked')?{linked:Number(Boolean(raw.effect_linked))}:{})});bp=state.bp;assert(!raw.side_channel_uid,'Sidechain preset mapping is not confirmed');}
   assert([0,1,true,false].includes(bp),'Invalid preset bypass');return {type_id,config,enabled:Number(!bp),name:identity.class_name};
  });
 }
 function parse(text){assert(typeof text==='string'&&new TextEncoder().encode(text).length<=65536,'AFX preset exceeds 64 KiB');const doc=JSON.parse(text);assert(doc?.VERSION==='1.1.0','Expected a stock 1.1.0 .afx preset');decode(doc);return doc;}
 function encode(strip,snapshot){S.ready(snapshot);return encodeObserved(strip,snapshot.read_hydration);}
 function encodeObserved(strip,observed){
  assert(observed.afx_addressed?.includes(strip),'Addressed AFX read required');
  const slots=observed.afx_strips[strip];assert(slots?.length===4,'AFX chain unavailable');
  const effects=slots.filter(s=>s.type_id).map(slot=>{
   const id=slot.type_id,meta=C.metadata[id],raw=observed.afx_configs[`${id}#${slot.inst}`];assert(meta&&raw,`AFX ${id}#${slot.inst} parameters unavailable`);assert([0,1].includes(raw.enabled),'Unrecognized enabled byte');const bp=Number(!raw.enabled);let state;
   if(id===1){assert(raw.biquads?.length===5,'Five ClearQ bands required');state={bp,strips:raw.biquads.map(encodeEqBand)};}
   else if(id===2){assert(raw.ctrl===0,'Unrecognized compressor control byte');const v=values(id,raw);delete v.ctrl;const link=Boolean(v.linked);delete v.linked;state={...v,link,bypass:bp};}
   else if(id===3||id===4)state={...values(id,raw),bp};
   else {const v=values(id,raw);if(Object.hasOwn(v,'linked')){v.effect_linked=Boolean(v.linked);delete v.linked;}state={state:v,bp};}
   return {name:C.effects.find(e=>e.type_id===id).display_name,state};
  });
  const result={VERSION:'1.1.0',effects,linked:null};decode(result);return result;
 }
 function encodeNative(strip,snapshot){S.ready(snapshot);return encodeNativeObserved(strip,snapshot.read_hydration);}
 function encodeNativeObserved(strip,observed){
  assert(observed.afx_addressed?.includes(strip),'Addressed AFX read required');const slots=observed.afx_strips[strip];assert(slots?.length===4,'AFX chain unavailable');
  const result={VERSION:'antelopecontrol.afx-chain/1',effects:slots.filter(s=>s.type_id).map(s=>{const raw=observed.afx_configs[`${s.type_id}#${s.inst}`];assert(raw&&[0,1].includes(raw.enabled),'AFX parameters unavailable');return{type_id:s.type_id,config:s.type_id===1?{biquads:copy(raw.biquads)}:values(s.type_id,raw),enabled:raw.enabled};}),linked:null};decode(result);return result;
 }
 function recipe(types,wanted){
  const current=[...types],steps=[];
  for(let i=0;i<wanted.length;i++){
   if(current[i]===wanted[i])continue;
   const found=current.indexOf(wanted[i],i+1);
   if(found>=0){steps.push({action:'move',from:found,to:i});current.splice(i,0,...current.splice(found,1));}
   else{
    if(current.length===4){
     // Free a slot the rest of the chain will not reuse, so no effect is removed and then loaded again.
     const need={};for(const t of wanted.slice(i))need[t]=(need[t]||0)+1;
     let drop=-1;for(let k=i;k<current.length;k++){if(need[current[k]]>0)need[current[k]]--;else drop=k;}
     assert(drop>=i,'No free AFX slot for the preset');
     steps.push({action:'remove',slot:drop});current.splice(drop,1);
    }
    steps.push({action:'load',type_id:wanted[i]});current.push(wanted[i]);
    if(current.length-1!==i){steps.push({action:'move',from:current.length-1,to:i});current.splice(i,0,...current.splice(current.length-1,1));}
   }
  }
  while(current.length>wanted.length){steps.push({action:'remove',slot:current.length-1});current.pop();}
  return steps;
 }
 function prepare(document,strip,snapshot){
  S.ready(snapshot);assert(Number.isInteger(strip)&&strip>=0&&strip<36,'Invalid AFX strip');O.requireStrips(snapshot,[strip]);
  const effects=decode(document),r=snapshot.read_hydration;assert(r.afx_addressed?.length===36,'Read all 36 addressed strips first');
  if(effects.length)V.requireProfile(snapshot,strip,effects.length);
  const slots=r.afx_strips[strip],current=slots.filter(v=>v.type_id).map(v=>v.type_id),wanted=effects.map(e=>e.type_id);
  // Slot numbers below count occupied slots from 0, so a chain with an empty slot before a filled one is refused.
  assert(slots.every((v,i)=>!v.type_id||slots.slice(0,i).every(u=>u.type_id)),'AFX chain has a gap; reload it before applying a preset');
  const paired=r.stereo_links?.afx?.[Math.floor(strip/2)];assert(typeof paired==='boolean','AFX links unavailable');
  assert(document.linked==null||document.linked===paired,'Preset link state differs from the current chain; no link change is inferred');
  if(paired&&effects.length)V.requireProfile(snapshot,strip^1,effects.length);
  if(paired)assert(equal(current,r.afx_strips[strip^1].filter(v=>v.type_id).map(v=>v.type_id)),'Linked AFX chains differ');
  // Prove a complete recovery preset before replacing occupied slots.
  const backup=encodeNative(strip,snapshot),copies=paired?2:1;
  if(paired)assert(equal(decode(backup),decode(encodeNative(strip^1,snapshot))),'Linked AFX parameter states differ; save each chain before replacement');
  for(const type_id of new Set(wanted)){
   const available=r.afx_available?.find(v=>v.type_id===type_id)?.count,remaining=r.afx_remaining_featured?.find(v=>v.type_id===type_id)?.count;
   assert(Number.isInteger(available)&&Number.isInteger(remaining),'AFX capacity unavailable');
   const used=Object.values(r.afx_strips).flat().filter(v=>v.type_id===type_id).length;
   const before=current.filter(v=>v===type_id).length*copies,after=wanted.filter(v=>v===type_id).length*copies;
   // Stock reports additional available instances; pool IDs have separate fixed limits.
   const growth=after-before,capacity=V.poolLimit(type_id);
   assert(growth<=available&&growth<=remaining&&used+growth<=capacity,`${C.effects.find(e=>e.type_id===type_id)?.display_name||type_id}: insufficient supported or licensed instances`);
  }
  const steps=recipe(current,wanted);
  return {version:1,document:copy(document),strip,device_epoch:snapshot.device_epoch,device:copy(snapshot.device),before:copy(slots),paired,backup,effects,steps,
   total:steps.length+effects.reduce((n,e)=>n+(e.type_id===1?5:1)+1,0)};
 }
 async function execute(plan,transport,options={}){
  plan=copy(plan);assert(plan.version===1,'Unsupported AFX plan');
  const deadline=Date.now()+S.MAX_MS,report={phase:'running',completed:0,total:plan.total,receipts:[],error:null};const notify=()=>options.onProgress?.(copy(report));
  let state=await transport.snapshot();S.ready(state,plan.device_epoch,S.canonical(plan.device));
  const refreshed=prepare(plan.document,plan.strip,state);assert(equal(refreshed.before,plan.before)&&equal(refreshed.backup,plan.backup)&&refreshed.paired===plan.paired&&equal(refreshed.effects,plan.effects)&&equal(refreshed.steps,plan.steps)&&refreshed.total===plan.total,'AFX changed since preview; review again');
  await options.onBackup?.(copy(plan.backup));let expected=copy(plan.before);
  const check=async()=>{assert(Date.now()<deadline&&!options.cancelled?.(),'AFX preset cancelled or deadline reached');const s=await transport.snapshot();S.ready(s,plan.device_epoch,S.canonical(plan.device));return s;};
  const apply=async(label,intent)=>{const receipt=await transport.control(intent,plan.device_epoch);assert(receipt.transmitted&&receipt.state_committed&&receipt.device_epoch===plan.device_epoch,'Unconfirmed AFX preset write');report.receipts.push({label,receipt});report.completed++;notify();};
  state=await check();const afterBackup=prepare(plan.document,plan.strip,state);assert(equal(afterBackup.before,refreshed.before)&&equal(afterBackup.backup,refreshed.backup)&&afterBackup.paired===refreshed.paired&&equal(afterBackup.steps,refreshed.steps),'AFX changed while saving recovery; review again');notify();
  try{
   for(const edit of plan.steps){state=await check();assert(equal(state.read_hydration.afx_strips[plan.strip],expected),'AFX chain changed during preset');await apply(`Chain ${edit.action}`,{type:'edit_afx_rack',strip:plan.strip,expected,edit});state=await check();expected=copy(state.read_hydration.afx_strips[plan.strip]);}
   for(let index=0;index<plan.effects.length;index++){
    state=await check();const slot=state.read_hydration.afx_strips[plan.strip][index],effect=plan.effects[index];assert(slot.type_id===effect.type_id,'AFX slot identity changed');
    await transport.readParameters(slot.type_id,slot.inst,plan.device_epoch);state=await check();const raw=state.read_hydration.afx_configs[`${slot.type_id}#${slot.inst}`],meta=C.metadata[slot.type_id];
    const configs=slot.type_id===1?effect.config.biquads.map((v,i)=>({strip_id:i,...v})):[effect.config];
    for(const config of configs){
     const observed=slot.type_id===1?raw.biquads[config.strip_id]:raw;
     const expectedFields={...config};delete expectedFields.strip_id;
     const matches=Object.entries(expectedFields).every(([k,v])=>{const definition=meta.fields.find(f=>f[0]===k);let actual=observed[k];if(definition[2]<0&&['ubyte','uint8'].includes(definition[1])&&actual>127)actual-=256;return actual===v;});
     if(!matches||slot.type_id===4)await apply(`AFX ${index+1} parameters`,slot.type_id===4?{type:'set_cabinet_conf',inst_id:slot.inst,values:copy(config)}:{type:'set_afx_conf',plugin:meta.stem,inst_id:slot.inst,values:copy(config)});else{report.completed++;notify();}
    }
    state=await check();const enabled=state.read_hydration.afx_configs[`${slot.type_id}#${slot.inst}`].enabled;assert([0,1].includes(enabled),'Unrecognized enabled byte');
    if(enabled!==effect.enabled)await apply(`AFX ${index+1} bypass`,{type:'set_afx_bypass',type_id:slot.type_id,inst_id:slot.inst,bypassed:!effect.enabled});else{report.completed++;notify();}
   }
   state=await check();const final=decode(encodeNative(plan.strip,state));assert(equal(final,plan.effects),'AFX preset final readback differs');report.phase='complete';notify();return report;
  }catch(error){report.phase=options.cancelled?.()?'cancelled':'partial';report.error=String(error.message||error);notify();const failure=new Error(`AFX preset ${report.phase}: ${report.completed}/${report.total} steps. ${report.error}`);failure.report=report;throw failure;}
 }
 function factory(){return C.factory_presets.map(p=>{let reason=null;try{decode(p.document);}catch(e){reason=e.message;}return {...p,available:reason===null,reason};});}
 return {parse,decode,encode,encodeObserved,encodeNative,encodeNativeObserved,prepare,execute,recipe,factory,requireProfile:V.requireProfile,poolLimit:V.poolLimit};
});
