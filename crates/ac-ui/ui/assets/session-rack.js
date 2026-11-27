/* Stock session AFX addresses and bounded complete-rack recall. */
(function(root,factory){const api=factory(typeof module==='object'?require('./session-workflows.js'):root.SessionWorkflows,typeof module==='object'?require('./afx-presets.js'):root.AfxPresets,typeof module==='object'?require('./session-catalog.js'):root.SessionCatalog,typeof module==='object'?require('./afx-ownership.js'):root.AfxOwnership);if(typeof module==='object')module.exports=api;else root.SessionRack=api;})(typeof window==='object'?window:globalThis,function(S,A,C,O){
 'use strict';
 const copy=S.clone,same=(a,b)=>S.canonical(a)===S.canonical(b),assert=(v,m)=>{if(!v)throw Error(m);};
 const PREFIX='com.antelope.components.common.afx',empty=()=>({VERSION:'1.1.0',effects:[],linked:null});
 function normalize(m,validate=true){
  if(m===null||Array.isArray(m)&&m.length===0)return empty();
  assert(m&&typeof m==='object'&&!Array.isArray(m)&&[undefined,'1.0.0','1.1.0'].includes(m.VERSION),'Unsupported stock AFX memento');
  const value={...copy(m),VERSION:'1.1.0',linked:null};if(validate)A.decode(value);return value;
 }
 function fromStock(doc){
  const chains={},linkPatch={},warnings=[];let linking=null;
  for(const [id,c]of Object.entries(doc.session_components)){
   if(id===PREFIX){assert(c.cmp_version==='1.0.0','Unsupported stock AFX linking version');linking=c.cmp_session_memento;continue;}
   if(!id.startsWith(PREFIX+'#$#'))continue;
   const suffix=id.slice((PREFIX+'#$#').length);assert(/^(0|[1-9][0-9]?)$/.test(suffix)&&Number(suffix)<36,'Invalid stock AFX component address');
   assert(c.cmp_version===1&&c.cmp_grouped_by==='Afx','Unsupported stock AFX chain component');
   chains[Number(suffix)]=normalize(c.cmp_session_memento,false);linkPatch[Math.floor(Number(suffix)/2)]=false;
   if(chains[Number(suffix)].daw_slots?.length)warnings.push(`AFX ${suffix}: DAW automation slot metadata retained; plugin ownership is separate`);
  }
  if(linking!==null){assert(linking&&typeof linking==='object'&&!Array.isArray(linking),'Invalid AFX linking memento');
   for(const [id,v]of Object.entries(linking)){assert(/^(0|[1-9][0-9]?)$/.test(id)&&Number(id)<36&&typeof v==='boolean','Invalid stock AFX link address');assert(Number(id)%2===0||!v,'Stock AFX link masters must be even strips');if(Number(id)%2===0)linkPatch[Number(id)/2]=v;}
  }
  return {chains,linkPatch,warnings};
 }
 function desiredChains(data,s){
  if(data.afx_chains)return copy(data.afx_chains);
  const r=s.read_hydration,saved=data.afx_strips;if(!saved)return null;
  const ids=Object.keys(saved).map(Number).filter(i=>data.afx_addressed?.includes(i));
  if(!ids.some(i=>!same(saved[i].map(v=>v.type_id),r.afx_strips[i]?.map(v=>v.type_id))))return null;
  return Object.fromEntries(ids.map(i=>[i,A.encodeNativeObserved(i,data)]));
 }
 function prepare(data,s,withLinks){
  S.ready(s);const desired=desiredChains(data,s);if(!desired||!Object.keys(desired).length)return null;
  const r=s.read_hydration;assert(r.afx_addressed?.length===36&&Object.keys(r.afx_strips).length===36,'Full addressed AFX rack required');
  const pairs=[...new Set(Object.keys(desired).map(i=>{assert(/^(0|[1-9][0-9]?)$/.test(i)&&Number(i)<36,'Invalid saved AFX address');return Math.floor(Number(i)/2);}))].sort((a,b)=>a-b);
  if(withLinks&&data.stereo_links?.afx)for(let pair=0;pair<18;pair++)if(!pairs.includes(pair))pairs.push(pair);pairs.sort((a,b)=>a-b);
  const originals={},finalLinks=copy(r.stereo_links?.afx);assert(finalLinks?.length===18,'Complete AFX links required');
  if(withLinks&&data.stereo_links?.afx){assert(data.stereo_links.afx.length===18,'Incomplete saved AFX links');for(const pair of pairs){assert(typeof data.stereo_links.afx[pair]==='boolean','Invalid saved AFX link');finalLinks[pair]=data.stereo_links.afx[pair];}}
  for(const pair of pairs)for(const strip of [pair*2,pair*2+1]){originals[strip]=A.encodeNative(strip,s);desired[strip]??=copy(originals[strip]);A.decode(desired[strip]);}
  for(const pair of pairs)if(finalLinks[pair])assert(same(A.decode(desired[pair*2]),A.decode(desired[pair*2+1])),'Linked session AFX chains differ');
  const changed=Object.keys(desired).map(Number).filter(i=>!same(A.decode(desired[i]),A.decode(originals[i])));
  const topology=changed.filter(i=>!same(A.decode(desired[i]).map(e=>e.type_id),A.decode(originals[i]).map(e=>e.type_id)));
  const unlink=pairs.filter(i=>r.stereo_links.afx[i]&&(changed.some(s=>Math.floor(s/2)===i)||!finalLinks[i]));
  const relink=pairs.filter(i=>finalLinks[i]&&(!r.stereo_links.afx[i]||unlink.includes(i)));
  if(!changed.length&&!unlink.length&&!relink.length)return null;
  O.requireStrips(s,[...changed,...[...unlink,...relink].flatMap(i=>[i*2,i*2+1])]);
  for(const strip of changed){const count=A.decode(desired[strip]).length;if(count)A.requireProfile(s,strip,count);}
  for(const pair of relink)for(const strip of [pair*2,pair*2+1])A.requireProfile(s,strip,A.decode(desired[strip]).length);
  const beforeCounts={},afterCounts={};for(const slots of Object.values(r.afx_strips))for(const slot of slots)if(slot.type_id)beforeCounts[slot.type_id]=(beforeCounts[slot.type_id]||0)+1;
  Object.assign(afterCounts,beforeCounts);
  for(const id of Object.keys(desired)){for(const e of A.decode(originals[id]))afterCounts[e.type_id]--;for(const e of A.decode(desired[id]))afterCounts[e.type_id]=(afterCounts[e.type_id]||0)+1;}
  for(const [id,count]of Object.entries(afterCounts)){
   const tid=Number(id),growth=count-(beforeCounts[id]||0),available=r.afx_available?.find(v=>v.type_id===tid)?.count,featured=r.afx_remaining_featured?.find(v=>v.type_id===tid)?.count;
   assert(count<=A.poolLimit(tid),`AFX ${id}: supported instance pool exhausted`);
   // Only a type the recall adds more of needs free instances; unchanged or shrinking types need no count.
   assert(growth<=0||(Number.isInteger(available)&&Number.isInteger(featured)&&growth<=available&&growth<=featured),`AFX ${id}: insufficient available or licensed instances`);
  }
  const steps=unlink.length+relink.length+topology.reduce((n,i)=>n+A.decode(originals[i]).length+A.decode(desired[i]).length,0)+changed.reduce((n,i)=>n+A.decode(desired[i]).reduce((k,e)=>k+(e.type_id===1?5:1)+1,0),0);
  assert(steps<=S.MAX_OPS,'AFX rack exceeds operation budget');
  return {version:1,device_epoch:s.device_epoch,device:copy(s.device),desired,originals,changed,topology,pairs,unlink,relink,finalLinks,steps,before:{rack:copy(r.afx_strips),links:copy(r.stereo_links.afx),configs:copy(r.afx_configs)},data:copy(data),withLinks};
 }
 async function execute(plan,t,options={}){
  S.bounded(plan);plan=copy(plan);const deadline=Date.now()+S.MAX_MS,report={phase:'restoring AFX chains',completed:0,total:plan.steps,receipts:[]},notify=()=>{report.total=Math.max(report.total,report.completed);options.onProgress?.(copy(report));};
  const check=async()=>{assert(Date.now()<deadline&&!options.cancelled?.(),'AFX rack recall cancelled or deadline reached');const s=await t.snapshot();S.ready(s,plan.device_epoch,S.canonical(plan.device));O.requireStrips(s,[...plan.changed,...[...plan.unlink,...plan.relink].flatMap(i=>[i*2,i*2+1])]);return s;};
  let s=await check();assert(same(prepare(plan.data,s,plan.withLinks),plan),'AFX rack changed since preview; review again');
  let expectedRack=copy(plan.before.rack);const expectedDocs=copy(plan.originals),expectedLinks=copy(plan.before.links);
  const unchanged=s=>{assert(same(s.read_hydration.afx_strips,expectedRack)&&same(s.read_hydration.stereo_links.afx,expectedLinks),'AFX rack or links changed during recall');};
  const apply=async(label,intent)=>{s=await check();unchanged(s);const receipt=await t.control(intent,plan.device_epoch);assert(receipt.transmitted&&receipt.state_committed&&receipt.device_epoch===plan.device_epoch,'Unconfirmed AFX rack write');report.receipts.push({label,receipt});report.completed++;s=await check();for(const id of Object.keys(expectedRack))if(Number(id)!==intent.strip)assert(same(s.read_hydration.afx_strips[id],expectedRack[id]),'Unrelated AFX strip changed during recall');expectedRack=copy(s.read_hydration.afx_strips);notify();};
  const refresh=async()=>{await S.capture(t,{name:'AFX rack verification',refresh:false,cancelled:()=>Date.now()>=deadline||options.cancelled?.()});s=await check();unchanged(s);for(const id of Object.keys(expectedDocs))assert(same(A.decode(A.encodeNative(Number(id),s)),A.decode(expectedDocs[id])),`AFX ${id} parameters changed during recall`);return s;};
  notify();
  try{
   for(const pair of plan.unlink){await apply(`Unlink AFX ${pair}`,{type:'set_stereo_link',family:'afx',record:pair,linked:false});expectedLinks[pair]=false;}
   // Free every obsolete chain before allocating any target. Moving a full
   // amp/cabinet pool between strips must not need a spare third identity.
   for(const strip of plan.topology){while(expectedRack[strip].some(e=>e.type_id)){const slot=expectedRack[strip].filter(e=>e.type_id).length-1;await apply(`Clear AFX ${strip} slot ${slot}`,{type:'edit_afx_rack',strip,expected:copy(expectedRack[strip]),edit:{action:'remove',slot}});}expectedDocs[strip]=empty();}
   await refresh();
   for(const strip of plan.changed){s=await refresh();const candidate=A.prepare(plan.desired[strip],strip,s);const result=await A.execute(candidate,t,{cancelled:()=>Date.now()>=deadline||options.cancelled?.(),onProgress:r=>options.onProgress?.({...copy(report),phase:`AFX ${strip}: ${r.phase} ${r.completed}/${r.total}`})});report.receipts.push(...result.receipts);report.completed+=candidate.total;expectedDocs[strip]=copy(plan.desired[strip]);s=await check();for(const id of Object.keys(expectedRack))if(Number(id)!==strip)assert(same(s.read_hydration.afx_strips[id],expectedRack[id]),'Unrelated AFX strip changed during recall');expectedRack=copy(s.read_hydration.afx_strips);notify();}
   await refresh();
   for(const pair of plan.relink){await apply(`Link AFX ${pair}`,{type:'set_stereo_link',family:'afx',record:pair,linked:true});expectedLinks[pair]=true;}
   await refresh();for(const id of Object.keys(plan.desired))assert(same(A.decode(A.encodeNative(Number(id),s)),A.decode(plan.desired[id])),`AFX ${id} final chain differs`);
   report.phase='complete';report.completed=report.total;notify();return report;
  }catch(error){report.phase=options.cancelled?.()?'cancelled':'partial';report.error=String(error.message||error);notify();const failure=Error(`AFX rack ${report.phase}: ${report.error}`);failure.report=report;throw failure;}
 }
 function toStock(doc,snapshot){
  const d=doc.observed;if(!d.afx_strips)return {};
  const components={};
  for(const [id,slots]of Object.entries(d.afx_strips)){if(!d.afx_addressed?.includes(Number(id)))continue;assert(Number(id)<36,'Invalid AFX address');const key=PREFIX+'#$#'+id,template=C.templates[key];assert(template,'Missing stock AFX component');const m=A.encodeObserved(Number(id),d);delete m.linked;components[key]={...copy(template),cmp_session_memento:{...m,daw_slots:[]}};}
  if(d.stereo_links?.afx){assert(d.stereo_links.afx.length===18,'Incomplete AFX links');components[PREFIX]={cmp_id:PREFIX,cmp_version:'1.0.0',cmp_category:'Special effects',cmp_display_name:'AfxStereoLinking',cmp_default_persist:true,cmp_description:'',cmp_grouped_by:null,cmp_session_memento:Object.fromEntries(Array.from({length:36},(_,i)=>[i,i%2===0?Boolean(d.stereo_links.afx[i/2]):false]))};}
  return components;
 }
 return Object.freeze({fromStock,prepare,execute,toStock,normalize});
});
