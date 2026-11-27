/* Explicit stock AFX link/unlink, chain cloning and pair recovery. */
(function(root,factory){const api=factory(typeof module==='object'?require('./session-workflows.js'):root.SessionWorkflows,typeof module==='object'?require('./afx-presets.js'):root.AfxPresets,typeof module==='object'?require('./afx-ownership.js'):root.AfxOwnership);if(typeof module==='object')module.exports=api;else root.AfxLinks=api;})(typeof window==='object'?window:globalThis,function(S,A,O){
 'use strict';
 const assert=(v,m)=>{if(!v)throw Error(m);},copy=S.clone,same=(a,b)=>S.canonical(a)===S.canonical(b);
 const index=v=>{assert(Number.isInteger(v)&&v>=0&&v<18,'Invalid AFX pair');return v;};
 function ready(s,pair){S.ready(s);index(pair);O.requireStrips(s,[pair*2,pair*2+1]);assert(s.read_hydration.afx_addressed?.length===36,'Read all 36 addressed AFX strips first');assert(s.read_hydration.stereo_links?.afx?.length===18&&typeof s.read_hydration.stereo_links.afx[pair]==='boolean','AFX links unavailable');assert(s.control_commands?.includes('set_stereo_link'),'AFX linking unavailable on this owner');}
 const chains=(pair,s)=>[A.encodeNative(pair*2,s),A.encodeNative(pair*2+1,s)];
 function validateRecovery(b){
  S.bounded(b);assert(b?.format==='antelopecontrol.afx-pair'&&b.version===1,'Invalid AFX pair recovery');index(b.pair);assert(typeof b.linked==='boolean'&&Array.isArray(b.chains)&&b.chains.length===2,'Incomplete AFX pair recovery');
  for(const doc of b.chains)A.decode(doc);assert(b.device&&typeof b.device.serial==='string','Missing recovery device');
  if(b.linked)assert(same(A.decode(b.chains[0]),A.decode(b.chains[1])),'Linked recovery chains differ');return b;
 }
 function backup(pair,s){return validateRecovery({format:'antelopecontrol.afx-pair',version:1,pair,device:copy(s.device),linked:s.read_hydration.stereo_links.afx[pair],chains:chains(pair,s)});}
 function view(pair,s){return {rack:copy(s.read_hydration.afx_strips),links:copy(s.read_hydration.stereo_links.afx),chains:chains(pair,s)};}
 function prepare(pair,linked,s){
  ready(s,pair);assert(typeof linked==='boolean','Invalid link state');const before=s.read_hydration.stereo_links.afx[pair];assert(before!==linked,'AFX pair already has this link state');
  if(linked)for(const strip of [pair*2,pair*2+1])A.requireProfile(s,strip,s.read_hydration.afx_strips[strip].filter(v=>v.type_id).length);
  const recovery=backup(pair,s),clone=linked?A.prepare(recovery.chains[0],pair*2+1,s):null;
  return {version:1,pair,linked,device_epoch:s.device_epoch,device:copy(s.device),before:view(pair,s),backup:recovery,clone,total:1+(clone?.total||0)};
 }
 async function refreshPair(pair,t,epoch,device,options,deadline){
  const check=()=>assert(Date.now()<deadline&&!options.cancelled?.(),'AFX link cancelled or deadline reached');check();
  await t.readRack(epoch);let s=await t.snapshot();S.ready(s,epoch,S.canonical(device));
  const ids=new Map([pair*2,pair*2+1].flatMap(i=>s.read_hydration.afx_strips[i]).filter(v=>v.type_id).map(v=>[`${v.type_id}#${v.inst}`,v]));
  const bankReads=new Set();
  for(const slot of ids.values()){if([3,4].includes(slot.type_id)&&bankReads.has(slot.type_id))continue;bankReads.add(slot.type_id);check();await t.readParameters(slot.type_id,slot.inst,epoch);s=await t.snapshot();S.ready(s,epoch,S.canonical(device));}
  check();return s;
 }
 async function execute(plan,t,options={}){
  S.bounded(plan);plan=copy(plan);assert(plan.version===1,'Unsupported AFX link plan');const deadline=Date.now()+S.MAX_MS;
  const report={phase:'running',completed:0,total:plan.total,receipts:[],error:null},notify=()=>options.onProgress?.(copy(report));
  const check=async()=>{assert(Date.now()<deadline&&!options.cancelled?.(),'AFX link cancelled or deadline reached');const s=await t.snapshot();S.ready(s,plan.device_epoch,S.canonical(plan.device));return s;};
  const before=await check(),fresh=prepare(plan.pair,plan.linked,before);assert(same(fresh,plan),'AFX pair changed since preview; review again');
  await options.onBackup?.(copy(plan.backup));
  const afterBackup=await check();assert(same(prepare(plan.pair,plan.linked,afterBackup),fresh),'AFX pair changed while saving recovery; review again');notify();
  try{
   if(plan.clone){
    const result=await A.execute(plan.clone,t,{cancelled:()=>Date.now()>=deadline||options.cancelled?.(),onProgress:r=>{report.phase='copying left chain';report.completed=r.completed;notify();}});
    report.receipts.push(...result.receipts);report.completed=plan.clone.total;
   }
   let s=await refreshPair(plan.pair,t,plan.device_epoch,plan.device,options,deadline);
   assert(same(s.read_hydration.stereo_links.afx,plan.before.links),'AFX links changed during preparation');
   for(let strip=0;strip<36;strip++)if(strip!==plan.pair*2+1||!plan.linked)assert(same(s.read_hydration.afx_strips[strip],plan.before.rack[strip]),'AFX rack changed during preparation');
   const current=chains(plan.pair,s);assert(same(A.decode(current[0]),A.decode(plan.backup.chains[0])),'Left AFX chain changed during preparation');
   assert(same(A.decode(current[1]),A.decode(plan.linked?plan.backup.chains[0]:plan.backup.chains[1])),'Right AFX chain changed during preparation');
   await check();const receipt=await t.control({type:'set_stereo_link',family:'afx',record:plan.pair,linked:plan.linked},plan.device_epoch);
   assert(receipt.transmitted&&receipt.state_committed&&receipt.device_epoch===plan.device_epoch,'Unconfirmed AFX link write');report.receipts.push({label:plan.linked?'Link AFX pair':'Unlink AFX pair',receipt});report.completed++;
   s=await check();assert(s.read_hydration.stereo_links.afx[plan.pair]===plan.linked,'AFX link final readback differs');assert(same(chains(plan.pair,s),current),'AFX pair parameters changed during link');
   await S.capture(t,{name:'After AFX pair change',refresh:false,cancelled:()=>Date.now()>=deadline||options.cancelled?.()});
   report.phase='complete';notify();return report;
  }catch(error){report.phase=options.cancelled?.()?'cancelled':'partial';report.error=String(error.message||error);notify();const failure=Error(`AFX link ${report.phase}: ${report.completed}/${report.total} steps. ${report.error}`);failure.report=report;throw failure;}
 }
 async function recover(b,t,options={}){
  validateRecovery(b);const original=copy(b),epoch=(await t.snapshot()).device_epoch,deadline=Date.now()+S.MAX_MS;
  const report={phase:'recovering',completed:0,total:3,receipts:[]};const progress=()=>options.onProgress?.(copy(report));
  let s=await refreshPair(b.pair,t,epoch,b.device,options,deadline);ready(s,b.pair);assert(same(s.device,b.device),'Recovery belongs to a different device');
  if(s.read_hydration.stereo_links.afx[b.pair]){
   const plan=prepare(b.pair,false,s),result=await execute(plan,t,{...options,onBackup:undefined});report.receipts.push(...result.receipts);
  }
  for(let offset=0;offset<2;offset++){
   s=await refreshPair(b.pair,t,epoch,b.device,options,deadline);
   const plan=A.prepare(b.chains[offset],b.pair*2+offset,s);
   const result=await A.execute(plan,t,{cancelled:()=>Date.now()>=deadline||options.cancelled?.()});report.receipts.push(...result.receipts);report.completed++;progress();
  }
  s=await refreshPair(b.pair,t,epoch,b.device,options,deadline);
  if(b.linked){const result=await execute(prepare(b.pair,true,s),t,{...options,onBackup:undefined});report.receipts.push(...result.receipts);s=await t.snapshot();}
  assert(same(chains(b.pair,s),original.chains)&&s.read_hydration.stereo_links.afx[b.pair]===b.linked,'AFX recovery final state differs');await S.capture(t,{name:'After AFX pair recovery',refresh:false,cancelled:()=>Date.now()>=deadline||options.cancelled?.()});report.phase='complete';report.completed=3;progress();return report;
 }
 return Object.freeze({prepare,execute,recover,validateRecovery});
});
