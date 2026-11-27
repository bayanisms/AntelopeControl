/* Current hardware/licensed capacity and the verified editor identity range. */
(function(root,factory){const api=factory();if(typeof module==='object')module.exports=api;else root.AfxAvailability=api;})(typeof window==='object'?window:globalThis,function(){
 'use strict';
 const poolLimit=id=>[3,4,9,29,32,33,34,36,37,41].includes(id)?2:16;
 const valid=n=>Number.isInteger(n)&&n>=0;
 function profile(state){
  const v=state.afx_limits??state.read_hydration?.afx_limits;
  return v&&valid(v.input_channels)&&v.input_channels<=4&&valid(v.slots_per_strip)&&v.slots_per_strip<=4&&valid(v.daw_channels)&&v.daw_channels<=32?v:null;
 }
 function allows(state,strip,count=0){
  const v=profile(state);
  return Boolean(v&&valid(strip)&&strip<36&&valid(count)&&count<=v.slots_per_strip&&(strip<4?strip<v.input_channels:strip-4<v.daw_channels));
 }
 function requireProfile(state,strip,count){if(!allows(state,strip,count))throw Error('AFX channel or chain exceeds the current device profile, or profile is unavailable');}
 function rows(state,copies=1){
  if(![1,2].includes(copies))throw Error('One or two processor instances required');
  const hardware=new Map((state.afx_available||[]).filter(v=>v.type_id>0).map(v=>[v.type_id,v.count]));
  const licensed=new Map((state.afx_remaining_featured||[]).filter(v=>v.type_id>0).map(v=>[v.type_id,v.count]));
  const used=new Map();
  for(const channel of state.afx_channels||[])for(const slot of channel.slots||[]){
   if(!slot.type_id)continue;
   if(!used.has(slot.type_id))used.set(slot.type_id,new Set());
   used.get(slot.type_id).add(slot.inst);
  }
  return [...new Set([...hardware.keys(),...licensed.keys()])].sort((a,b)=>a-b).map(type_id=>{
   const available=hardware.get(type_id),featured=licensed.get(type_id),editor=Boolean(state.afx_editors?.[type_id]);
   const known=valid(available)&&valid(featured),occupied=used.get(type_id)||new Set();
   const free=Array.from({length:poolLimit(type_id)},(_,i)=>i).filter(i=>!occupied.has(i)).length;
   const remaining=known?Math.min(available,featured,free):null;
   const addable=editor&&remaining!==null?Math.floor(remaining/copies):0;
   const status=!known?'Waiting for device':!editor?'Editor unavailable':featured<copies?'License limit':available<copies?'Device capacity reached':free<copies?'Supported slots in use':'Ready';
   return {type_id,remaining,addable,status,editor,known};
  });
 }
 function choices(state,channel){
  const count=(channel.slots||[]).filter(v=>v.type_id).length;
  if(!allows(state,channel.strip_id,count+1)||(channel.stereo_link?.linked===true&&!allows(state,channel.strip_id^1,count+1)))return [];
  const copies=channel.stereo_link?.linked===true?2:1;
  return rows(state,copies).filter(v=>v.addable>0);
 }
 return Object.freeze({rows,choices,poolLimit,profile,allows,requireProfile});
});
