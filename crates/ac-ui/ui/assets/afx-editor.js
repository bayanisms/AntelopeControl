/* Reviewed AFX edits: current connection, topology, full parameters and receipt. */
(function(root,factory){const api=factory(typeof module==='object'?require('./afx-availability.js'):root.AfxAvailability,typeof module==='object'?require('./afx-ownership.js'):root.AfxOwnership);if(typeof module==='object')module.exports=api;else root.AfxEditor=api;})(typeof window==='object'?window:globalThis,function(V,O){
 'use strict';
 const clone=v=>JSON.parse(JSON.stringify(v)),assert=(v,m)=>{if(!v)throw Error(m);};
 const canonical=v=>JSON.stringify(v,(_,x)=>x&&typeof x==='object'&&!Array.isArray(x)?Object.fromEntries(Object.keys(x).sort().map(k=>[k,x[k]])):x);
 const same=(a,b)=>canonical(a)===canonical(b),internal=new Set(['ctrl','linked','side_channel_uid']);
 const editable=meta=>meta.fields.filter(([name])=>!internal.has(name));
 function placements(state,typeId,instance){
  return (state.afx_channels||[]).filter(ch=>ch.slots.some(s=>s.type_id===typeId&&s.inst===instance))
   .map(ch=>({strip:ch.strip_id,slots:ch.slots.map(s=>({type_id:s.type_id,inst:s.inst}))})).sort((a,b)=>a.strip-b.strip);
 }
 function prepare(state,typeId,instance,observed){
  const epoch=state.read_hydration_epoch,meta=state.afx_editors?.[typeId],values=state.afx_config_readbacks?.[`${typeId}#${instance}`];
  assert(typeof epoch==='string'&&/^[1-9][0-9]*$/.test(epoch),'Read current device settings before editing');
  assert(meta&&values,'Processor settings are unavailable');
  assert([0,1].includes(values.enabled),'Processor enable state is not recognized');
  assert(observed===undefined||same(observed,values),'Processor settings changed; reopen the editor');
  const positions=placements(state,typeId,instance);assert(positions.length,'Processor is no longer loaded');O.requireInstance(state,typeId,instance);
  for(const position of positions)V.requireProfile(state,position.strip,position.slots.filter(v=>v.type_id).length);
  return {epoch,typeId,instance,meta:clone(meta),values:clone(values),positions};
 }
 function normalized(meta,values){
  return Object.fromEntries(meta.fields.map(([name,kind,low,high])=>{
   let value=values[name];if(low<0&&['uint8','ubyte'].includes(kind)&&value>127)value-=256;
   assert((kind==='float'?Number.isFinite(value):Number.isInteger(value))&&value>=low&&value<=high,`Invalid ${name.replaceAll('_',' ')}`);
   return [name,kind==='float'?Math.fround(value):value];
  }));
 }
 function defaults(plan,protocolMap){
  if([1,2,3,4].includes(plan.typeId))return null;
  const fields=protocolMap?.effects?.find(e=>e.type_id===plan.typeId)?.description;
  if(!fields)return null;
  const descriptions=new Map(fields.map(f=>[f.name,f])),values={};
  for(const [name,kind,low,high] of plan.meta.fields){
   let value=internal.has(name)?plan.values[name]:descriptions.get(name)?.default;
   if(low<0&&['ubyte','uint8'].includes(kind)&&value>127)value-=256;
   if(!(kind==='float'?Number.isFinite(value):Number.isInteger(value))||value<low||value>high)return null;
   values[name]=value;
  }
  return values;
 }
 // options.trustReadback skips the pre-write read when the caller's last write in
 // this epoch already confirmed the stored readback; the daemon re-reads before SET.
 async function apply(plan,proposal,transport,options={}){
  const check=()=>{
   const s=transport.state();assert(transport.ready()&&!transport.busy(),'Device controls are unavailable or another change is running');
   assert(s.read_hydration_epoch===plan.epoch&&same(placements(s,plan.typeId,plan.instance),plan.positions),'Processor connection or channel changed; reopen the editor');
   O.requireInstance(s,plan.typeId,plan.instance);for(const position of plan.positions)V.requireProfile(s,position.strip,position.slots.filter(v=>v.type_id).length);
   assert(same(s.afx_editors?.[plan.typeId]?.fields,plan.meta.fields),'Processor controls changed; reopen the editor');return s;
  };
  const fields=plan.meta.fields.map(f=>f[0]);assert(same(Object.keys(proposal).sort(),[...fields].sort()),'Incomplete processor settings');
  const values=normalized(plan.meta,proposal);
  assert(plan.values._opaque_tail===undefined||plan.values._opaque_tail===0,'This processor state needs a supported device profile before editing');
  for(const field of internal)if(Object.hasOwn(values,field))assert(values[field]===normalized({fields:plan.meta.fields.filter(f=>f[0]===field)},plan.values)[field],'Processor linking is managed by its channel');
  if(plan.typeId===1)assert(Number.isInteger(values.strip_id)&&values.strip_id>=0&&values.strip_id<5,'Invalid equalizer band');
  check();if(!options.trustReadback)await transport.read(plan.typeId,plan.instance);
  let s=check();assert(same(s.afx_config_readbacks?.[`${plan.typeId}#${plan.instance}`],plan.values),'Processor settings changed; reopen the editor');
  const selected=record=>plan.typeId===1?{...record?.biquads?.[values.strip_id],strip_id:values.strip_id}:record;
  let currentMatches=false;try{currentMatches=same(normalized(plan.meta,selected(plan.values)),values);}catch(_){/* A valid proposal may repair uninitialized settings. */}
  if(currentMatches)return{already_observed:true,transmitted:false,state_committed:false,device_epoch:plan.epoch};
  const receipt=await transport.write(plan.typeId,plan.instance,values,plan.meta.stem);
  assert(receipt?.transmitted&&receipt.state_committed&&String(receipt.device_epoch)===plan.epoch,'Processor update was not confirmed');
  s=check();const observed=s.afx_config_readbacks?.[`${plan.typeId}#${plan.instance}`];
  const actual=selected(observed);
  assert(observed&&same(normalized(plan.meta,actual),values)&&observed.enabled===plan.values.enabled,'Processor feedback differs from the requested settings');
  if(plan.typeId===1){assert(observed.biquads.length===5,'Incomplete equalizer feedback');for(let i=0;i<5;i++)if(i!==values.strip_id)assert(same(observed.biquads[i],plan.values.biquads[i]),'Another equalizer band changed');}
  for(const [key,value] of Object.entries(plan.values))if(!fields.includes(key)&&key!=='biquads')assert(same(observed[key],value),'Reserved processor state changed');
  return receipt;
 }
 return Object.freeze({prepare,normalized,defaults,editable,apply});
});
