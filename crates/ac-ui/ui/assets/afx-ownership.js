/* Cached native ownership. These guards never start a service or device read. */
(function(root,factory){const api=factory();if(typeof module==='object')module.exports=api;else root.AfxOwnership=api;})(typeof window==='object'?window:globalThis,function(){
 'use strict';
 const exact=v=>typeof v==='string'&&/^[1-9][0-9]*$/.test(v)&&BigInt(v)<=18446744073709551615n;
 const strip=v=>Number.isInteger(v)&&v>=0&&v<36;
 const key=v=>v&&exact(v.device_epoch)&&exact(v.lease_id)&&Number.isInteger(v.master)&&v.master>=4&&[1,2].includes(v.width)&&v.master+v.width<=36&&(v.width===1||v.master%2===0);
 const pending='Checking AFX2DAW ownership; wait for the next device update';
 function view(s){
  // An older daemon predates this service. Modern daemons always send the
  // property, including explicit null while their owner is busy.
  if(!Object.hasOwn(s,'afx2daw_ownership'))return {known:true,blocked:[],clients:0,recovering:0,reserved:0};
  const o=s.afx2daw_ownership,e=s.device_epoch??s.read_hydration_epoch;
  const unknown=()=>({known:false,blocked:[],clients:0,recovering:0,reserved:0,message:pending});
  if(!o||typeof o.prepared!=='boolean'||!Array.isArray(o.reserved_strips)||!Array.isArray(o.leases)||!Array.isArray(o.orphaned_leases))return unknown();
  if(o.reserved_strips.length>32||o.leases.length>32||o.orphaned_leases.length>128||o.reserved_strips.some(v=>!strip(v)||v<4)||new Set(o.reserved_strips).size!==o.reserved_strips.length)return unknown();
  if(o.prepared&&(!exact(e)||o.device_epoch!==e))return unknown();
  if(o.leases.some(l=>!key(l.key)||l.key.device_epoch!==o.device_epoch)||o.orphaned_leases.some(l=>!key(l.key)))return unknown();
  const blocked=new Set(o.prepared?o.reserved_strips:[]);
  for(const l of [...o.leases,...o.orphaned_leases])for(let i=0;i<l.key.width;i++)blocked.add(l.key.master+i);
  return {known:true,blocked:[...blocked].sort((a,b)=>a-b),clients:o.leases.length,recovering:o.orphaned_leases.length,reserved:o.prepared?o.reserved_strips.length:0};
 }
 function affected(s,strips){
  const result=new Set(strips);
  for(const id of strips){
   if(!strip(id))throw Error('Invalid AFX channel');
   const linked=s.read_hydration?.stereo_links?.afx?.[id>>1]??s.afx_channels?.find(c=>c.strip_id===id)?.stereo_link?.linked;
   if(linked===true)result.add(id^1);
  }
  return [...result];
 }
 function stripReason(s,id){
  const v=view(s);if(!v.known)return v.message;
  if(affected(s,[id]).some(i=>v.blocked.includes(i)))return 'Reserved for AFX2DAW; release its plugin channel before editing here';
  return null;
 }
 function requireStrips(s,ids){const v=view(s);if(!v.known)throw Error(v.message);for(const id of ids){const reason=stripReason(s,id);if(reason)throw Error(reason);}}
 function requireInstance(s,typeId,instance){
  const channels=s.afx_channels??Object.entries(s.read_hydration?.afx_strips||{}).map(([id,slots])=>({strip_id:Number(id),slots}));
  requireStrips(s,channels.filter(c=>c.slots.some(v=>v.type_id===typeId&&v.inst===instance)).map(c=>c.strip_id));
 }
 function requireIntent(s,intent,metadata=s.afx_editors){
  if(!intent)return;
  if(['set_power','set_sample_rate','set_sync_source','recall_preset'].includes(intent.type)){
   const v=view(s);if(!v.known)throw Error(v.message);
   if(v.clients||v.recovering)throw Error('Release AFX2DAW plugin channels before changing power, clock or a device preset');
  }
  if(intent.type==='edit_afx_rack')requireStrips(s,[intent.strip]);
  if(intent.type==='set_stereo_link'&&intent.family==='afx')requireStrips(s,[intent.record*2,intent.record*2+1]);
  if(['set_afx_conf','set_cabinet_conf','set_afx_bypass'].includes(intent.type)){
   const typeId=intent.type==='set_cabinet_conf'?4:intent.type_id??Number(Object.keys(metadata||{}).find(k=>metadata[k].stem===intent.plugin));
   requireInstance(s,typeId,intent.inst_id);
  }
 }
 function summary(s){
  const v=view(s);if(!v.known)return v.message;
  const phase=s.afx2daw_host?.phase;
  if(phase==='starting')return 'AFX2DAW · preparing channel ownership';
  if(phase==='recovering')return 'AFX2DAW · checking reconnected plugin channels';
  if(phase==='faulted')return 'AFX2DAW · control service needs attention';
  if(v.recovering)return `AFX2DAW · ${v.recovering} plugin channel${v.recovering===1?'':'s'} awaiting recovery`;
  if(v.reserved)return `AFX2DAW · ${v.clients} plugin channel${v.clients===1?'':'s'} in use · ${v.reserved} reserved strips`;
  return 'AFX2DAW · no reserved channels';
 }
 return Object.freeze({view,stripReason,requireStrips,requireInstance,requireIntent,summary});
});
