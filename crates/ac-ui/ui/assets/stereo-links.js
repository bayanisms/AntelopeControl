/* Stock preamp/mixer link initialization and verified recall; no implicit I/O. */
(function(root,factory){const api=factory(typeof module==='object'?require('./session-workflows.js'):root.SessionWorkflows,typeof module==='object'?require('./session-document.js'):root.SessionDocument);if(typeof module==='object')module.exports=api;else root.StereoLinks=api;})(typeof window==='object'?window:globalThis,function(S,D){
 'use strict';
 const assert=(v,m)=>{if(!v)throw Error(m);},copy=S.clone,same=(a,b)=>S.canonical(a)===S.canonical(b),MAX_MS=120000;
 const categories=family=>family==='preamps'?['inputs','phantom','mic','links']:['mixers','links'];
 function view(s,family){const r=s.read_hydration,c=s.decoded_0x73;return family==='preamps'?{preamps:copy(c.preamps),gains:copy(c.preamp_gains),mic:copy(r.mic_emulations),links:copy(r.stereo_links.preamps)}:{mixers:copy(r.mixers),links:copy(r.stereo_links.mixer)};}
 function prepare(family,record,linked,s){
  S.ready(s);assert(['preamps','mixer'].includes(family),'Unsupported stereo-link family');assert(Number.isInteger(record)&&record>=0&&record<(family==='preamps'?2:64),'Invalid stereo-link record');assert(typeof linked==='boolean','Invalid stereo-link state');
  const r=s.read_hydration,c=s.decoded_0x73,current=r.stereo_links?.[family];assert(current?.length===(family==='preamps'?2:64)&&current.every(v=>typeof v==='boolean'),'Current stereo-link records unavailable');assert(current[record]!==linked,'Pair already has this link state');
  const doc=D.capture(s,'Before stereo link'),before=view(s,family);let source,destination;
  if(family==='preamps'){
   source=record*2;destination=source+1;assert(c.preamps?.length===4&&c.preamp_gains?.length===4&&r.mic_emulations?.length===4,'Complete input/mic state required');
   assert(c.preamps.every(v=>v&&[0,1,2].includes(v.type)&&['phantom','phase_inv','hpf','zero_cross'].every(k=>[false,true,0,1].includes(v[k]))),'Complete known preamp flags required');
   const rows=r.mic_emulations.slice(source,source+2);assert(rows.every(v=>Number.isInteger(v.target)&&v.target>=0&&v.target<=4),'Unknown mic target; inspect or disable emulation first');assert(rows.every(v=>![1,4].includes(v.target)),'Mic emulation owns this link; use the mic editor');
   if(linked){for(const field of ['hpf','zero_cross'])assert(c.preamps[source][field]===c.preamps[destination][field],'Inputs have incompatible hidden preamp settings');
    doc.observed.cyclic.preamps[destination]=copy(c.preamps[source]);doc.observed.cyclic.preamp_gains[destination]=c.preamp_gains[source];doc.observed.mic_emulations[destination]=copy(r.mic_emulations[source]);
   }
  }else{
   const bank=Math.floor(record/16);source=(record%16)*2+1;destination=source+1;assert(r.mixers?.[bank]?.length===33,'Current mixer master and 32 inputs required');
   if(linked)doc.observed.mixers[bank][destination]={...copy(r.mixers[bank][source]),pan:r.mixers[bank][destination].pan};
  }
  // Copy while the device still reports an unlinked pair. This prevents
  // mirrored type/flag writes from touching the source input during setup.
  if(!linked)doc.observed.stereo_links[family][record]=false;
  const session=S.prepare(doc,s,linked?categories(family):['links']);
  const link_intent={type:'set_stereo_link',family,record,linked},operations=[...copy(session.operations),...(linked?[{label:'Enable stereo link',intent:link_intent}]:[])];assert(operations.length<=24,'Stereo-link operation exceeds budget');
  const expected=copy(before);expected.links[record]=linked;
  if(linked&&family==='preamps'){expected.preamps[destination]=copy(c.preamps[source]);expected.gains[destination]=c.preamp_gains[source];expected.mic[destination]=copy(r.mic_emulations[source]);}
  if(linked&&family==='mixer'){const bank=Math.floor(record/16);expected.mixers[bank][destination]=copy(doc.observed.mixers[bank][destination]);}
  return {version:1,family,record,linked,source,destination,device:copy(s.device),device_epoch:s.device_epoch,before,expected,session,link_intent,operations,total:operations.length};
 }
 async function execute(plan,t,options={}){
  S.bounded(plan);plan=copy(plan);assert(plan.version===1,'Unsupported stereo-link plan');let current=await t.snapshot();S.ready(current,plan.device_epoch,S.canonical(plan.device));
  const fresh=prepare(plan.family,plan.record,plan.linked,current);assert(same(fresh.before,plan.before)&&same(fresh.expected,plan.expected)&&fresh.session.review_key===plan.session.review_key,'Stereo-link settings changed since preview; review again');
  const deadline=Date.now()+MAX_MS,report={phase:'running',completed:0,total:fresh.total,receipts:[],error:null},notify=()=>options.onProgress?.(copy(report)),cancelled=()=>Date.now()>=deadline||options.cancelled?.();
  const check=async()=>{assert(!cancelled(),'Stereo-link cancelled or deadline reached');const s=await t.snapshot();S.ready(s,plan.device_epoch,S.canonical(plan.device));return s;};
  await options.onBackup?.(D.capture(current,'Before stereo link'));
  current=await check();assert(same(view(current,plan.family),fresh.before),'Stereo-link settings changed while saving recovery; review again');notify();
  try{
   let result;
   try{result=await S.execute(fresh.session,t,{cancelled,onProgress:r=>{report.phase=r.phase==='complete'?'copy confirmed':r.phase;report.completed=r.completed;notify();}});}catch(error){report.receipts.push(...(error.report?.receipts||[]));throw error;}
   report.receipts.push(...result.receipts);report.completed=result.completed;
   if(plan.linked){current=await check();const copied=copy(plan.expected);copied.links[plan.record]=false;assert(same(view(current,plan.family),copied),'Stereo-link inputs changed during copy; use saved recovery');
    report.phase='linking';notify();const receipt=await t.control(fresh.link_intent,plan.device_epoch);assert(receipt.transmitted&&receipt.state_committed&&receipt.device_epoch===plan.device_epoch,'Unconfirmed stereo-link write');report.receipts.push({label:'Enable stereo link',receipt});report.completed++;
   }
   current=await check();assert(same(view(current,plan.family),plan.expected),'Stereo-link final state differs; use saved recovery');report.phase='complete';notify();return report;
  }catch(error){report.phase=cancelled()?'cancelled':'partial';report.error=String(error.message||error);notify();const failed=Error(`Stereo-link ${report.phase}: ${report.completed}/${report.total}. ${report.error}`);failed.report=report;throw failed;}
 }
 function mixerPresentation(mixer){
  assert(Array.isArray(mixer?.sends),'Mixer unavailable');const start=mixer.indexed_records?1:0,solo=mixer.sends.slice(start).some(row=>Boolean(row.solo));
  return mixer.sends.map((row,i)=>({solo_mode:i>=start&&solo,mute_enabled:i<start||!solo,effective_mute:i>=start&&solo?!Boolean(row.solo):Boolean(row.mute),nominal_mute:Boolean(row.mute)}));
 }
 return {prepare,execute,view,categories,mixerPresentation,MAX_MS};
});
