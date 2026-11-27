/* Stock microphone catalog, availability, capsule configuration and recall. */
(function(root,factory){const api=factory(typeof module==='object'?require('./mic-catalog.js'):root.MicCatalog,typeof module==='object'?require('./session-workflows.js'):root.SessionWorkflows,typeof module==='object'?require('./session-document.js'):root.SessionDocument);if(typeof module==='object')module.exports=api;else root.MicControls=api;})(typeof window==='object'?window:globalThis,function(C,S,D){
 'use strict';
 const assert=(v,m)=>{if(!v)throw Error(m);},copy=S.clone,same=(a,b)=>S.canonical(a)===S.canonical(b),MAX_MS=120000;
 const integer=(v,lo,hi,label)=>{assert(Number.isInteger(v)&&v>=lo&&v<=hi,`Invalid ${label}`);return v;};
 const boolean=v=>{assert([false,true,0,1].includes(v),'Invalid channel swap');return Boolean(v);};
 const families=[{target:0,name:'Off'},...C.families.filter(f=>f.discrete4_supported)];
 const model=(target,id)=>C.models.find(m=>m.discrete4_supported&&m.target===target&&m.model===id)||null;
 function features(payload){assert(Array.isArray(payload)&&payload.length===200&&payload.every(v=>Number.isInteger(v)&&v>=0&&v<=255),'Current feature availability unavailable');return Object.fromEntries(C.feature_fields.map(f=>{let value=0;for(let bit=0;bit<f.width;bit++)value|=((payload[1+Math.floor((f.start_bit+bit)/8)]>>((f.start_bit+bit)%8))&1)<<bit;return [f.name,value];}));}
 function enabled(flags,target,id=0){const m=model(target,id),base=model(target,0);return Boolean(m&&base&&flags?.device_assigned===1&&flags[base.feature_name]===1&&flags[m.feature_name]===1);}
 function available(snapshot){const flags=features(snapshot.read_hydration?.feature_mask);return {flags,families:families.map(f=>({...f,enabled:f.target===0||enabled(flags,f.target)})),models:C.models.filter(m=>m.discrete4_supported).map(m=>({...m,enabled:enabled(flags,m.target,m.model)}))};}
 function polar(m,pattern){if(!m?.has_pattern)return 0;return m.min_pangle+(m.max_pattern===m.min_pattern?0:pattern/(m.max_pattern-m.min_pattern)*(m.max_pangle-m.min_pangle));}
 function patternFor(m,value){assert(m?.has_pattern,'This microphone has a fixed pattern');const span=m.max_pangle-m.min_pangle;return Math.trunc(m.min_pattern+(span===0?0:(value-m.min_pangle)/span*(m.max_pattern-m.min_pattern)));}
 function polarPoints(m,value){const rear=polar(m,value);return C.polar_samples.map(([front,back,angle])=>{const radius=front+rear*back;return {positive:[Math.max(0,radius)*Math.sin(angle)/4,Math.max(0,radius)*Math.cos(angle)/4],negative:[Math.max(0,-radius)*Math.sin(angle)/4,Math.max(0,-radius)*Math.cos(angle)/4]};});}
 const supports=(m,value)=>Boolean(m?.has_pattern&&value>=Math.min(m.min_pangle,m.max_pangle)&&value<=Math.max(m.min_pangle,m.max_pangle));
 function patternLabel(m,value){if(!m?.has_pattern)return 'Fixed pattern';if(m.min_pattern!==m.max_pattern&&(value<m.min_pattern||value>m.max_pattern))return `Unrecognized pattern ${value}`;const p=polar(m,value);return p===1?'Omni':p===0?'Cardioid':p===-1?'Figure 8':`Pattern ${value}`;}
 function validateRow(row,snapshot,channel,mode=snapshot.decoded_0x73?.preamps?.[channel]?.type){
  integer(channel,0,3,'mic input');for(const k of ['target','emu_model','pattern'])integer(row[k],0,255,k);boolean(row.ch_swap);
  if(row.target===0)return;
  assert(mode===0,'Mic emulation requires Mic input');const m=model(row.target,row.emu_model);assert(m,'Unsupported Discrete4 microphone model');
  assert(enabled(features(snapshot.read_hydration?.feature_mask),row.target,row.emu_model),'Mic target/model is not enabled on the device');
  if(m.has_pattern&&m.min_pattern!==m.max_pattern)integer(row.pattern,m.min_pattern,m.max_pattern,'microphone pattern');
 }
 function remember(history,rows){
  const h=copy(history||{version:1,channels:{}});S.bounded(h);assert(h.version===1&&h.channels&&typeof h.channels==='object','Invalid microphone history');
  assert(rows?.length===4,'Four mic records required');rows.forEach((r,ch)=>{const channel=h.channels[ch]??={};const target=channel[r.target]??={model:0,patterns:{}};target.model=r.emu_model;target.patterns[r.emu_model]=r.pattern;});return h;
 }
 function selection(snapshot,channel,target,history={version:1,channels:{}}){
  const rows=snapshot.read_hydration.mic_emulations,r=rows[channel],saved=history.channels?.[channel]?.[target];
  const id=r.target===target?r.emu_model:saved?.model??0,m=model(target,id),pattern=r.target===target?r.pattern:saved?.patterns?.[id]??m?.initial_pattern??0;
  return {model:id,pattern};
 }
 function prepare(snapshot,channel,configuration,history=null){
  S.ready(snapshot);integer(channel,0,3,'mic input');S.bounded(configuration);assert(configuration&&typeof configuration==='object','Mic configuration required');
  assert(Object.keys(configuration).every(k=>['target','model','pattern','channel_swap','bottom','top','preset','swap_capsules'].includes(k)),'Unknown microphone configuration field');
  const r=snapshot.read_hydration,c=snapshot.decoded_0x73,rows=copy(r.mic_emulations);assert(rows?.length===4&&c.preamps?.length===4&&c.preamp_gains?.length===4&&r.stereo_links?.preamps?.length===2,'Complete preamp/mic state required');
  const target=integer(configuration.target,0,4,'mic target');
  history=remember(history,rows);const original=copy(rows),doc=D.capture(snapshot,'Microphone configuration'),affected=new Set();
  const oldGroup=ch=>rows[ch].target===4?[0,1,2,3]:rows[ch].target===1?[ch&~1,ch|1]:[ch];
  const group=target===4?[0,1,2,3]:target===1?[channel&~1,channel|1]:[channel];
  const switching=rows[channel].target!==target||group.some(ch=>rows[ch].target!==target);
  oldGroup(channel).forEach(ch=>affected.add(ch));group.forEach(ch=>oldGroup(ch).forEach(i=>affected.add(i)));
  if(switching||target===0)for(const ch of affected)rows[ch].target=0;
  const swap=configuration.channel_swap===undefined?Boolean(original[channel].ch_swap):boolean(configuration.channel_swap);
  const wanted=(ch,config)=>{const selected=selection(snapshot,ch,target,history),id=integer(config?.model??selected.model,0,255,'model'),m=model(target,id);assert(m,'Unsupported microphone model');
   const saved=history.channels?.[ch]?.[target],value=config?.pattern??(id===selected.model?selected.pattern:saved?.patterns?.[id]??m.initial_pattern);
   return {target,emu_model:id,ch_swap:Number(swap),pattern:integer(value,0,255,'pattern')};};
  if(target===4){
   for(const value of [configuration.bottom,configuration.top])if(value!==undefined)assert(value&&typeof value==='object'&&!Array.isArray(value)&&Object.keys(value).every(k=>['model','pattern'].includes(k)),'Invalid capsule configuration');
   let bottom=wanted(0,configuration.bottom),top=wanted(2,configuration.top);
   if(configuration.swap_capsules!==undefined&&boolean(configuration.swap_capsules))[bottom,top]=[top,bottom];
   if(configuration.preset){assert(['XY','MS','BL'].includes(configuration.preset),'Unknown stereo pattern preset');const b=model(4,bottom.emu_model),t=model(4,top.emu_model);let bp,tp;
    if(configuration.preset==='XY'){assert(supports(b,0)&&supports(t,0),'Both capsules need cardioid for XY');bp=tp=0;}
    else if(configuration.preset==='BL'){assert(supports(b,-1)&&supports(t,-1),'Both capsules need figure 8 for Blumlein');bp=tp=-1;}
    else if(supports(t,0)&&supports(b,-1)){bp=-1;tp=0;}else{assert(supports(b,0)&&supports(t,-1),'MS needs cardioid and figure 8 capsules');bp=0;tp=-1;}
    bottom.pattern=patternFor(b,bp);top.pattern=patternFor(t,tp);
   }
   for(const ch of group)rows[ch]=copy(ch<2?bottom:top);
  }else if(target){const row=wanted(channel,configuration);for(const ch of group)rows[ch]=copy(row);}
  if(target&&switching&&[1,4].includes(target)){
   const master=c.preamps[channel];for(const ch of group){
    for(const field of ['hpf','zero_cross'])assert(c.preamps[ch][field]===master[field],'Inputs have incompatible preamp settings');
    doc.observed.cyclic.preamps[ch]={...doc.observed.cyclic.preamps[ch],type:0,phase_inv:master.phase_inv,phantom:master.phantom};doc.observed.cyclic.preamp_gains[ch]=c.preamp_gains[channel];
   }
  }
  if(target===1)doc.observed.stereo_links.preamps[channel>>1]=true;
  if(target===4)doc.observed.stereo_links.preamps=[true,true];
  // The stock mic loader switches the input to Mic and powers the microphone
  // automatically. Make those analog changes explicit in the preview and
  // confirm them before activation; linked partners follow.
  const powerInputs=new Set();if(target)for(const ch of group){powerInputs.add(ch);if(doc.observed.stereo_links.preamps[ch>>1])powerInputs.add(ch^1);}
  for(const ch of powerInputs)Object.assign(doc.observed.cyclic.preamps[ch],{type:0,phantom:1});
  doc.observed.mic_emulations=rows;
  for(let ch=0;ch<4;ch++)if(!same(rows[ch],original[ch]))validateRow(rows[ch],snapshot,ch,doc.observed.cyclic.preamps[ch].type);
  const session=S.prepare(doc,snapshot,['inputs','phantom','mic','links']);assert(session.operations.length<=64,'Microphone operation exceeds budget');
  return {version:1,channel,configuration:copy(configuration),history,power_inputs:[...powerInputs].sort(),device_epoch:snapshot.device_epoch,device:copy(snapshot.device),session,expected:{mic:rows,preamps:doc.observed.cyclic.preamps,gains:doc.observed.cyclic.preamp_gains,links:doc.observed.stereo_links.preamps},review_key:S.canonical({mic:original,preamps:c.preamps,gains:c.preamp_gains,links:r.stereo_links.preamps,features:r.feature_mask})};
 }
 async function execute(plan,transport,options={}){
  S.bounded(plan);plan=copy(plan);assert(plan.version===1,'Unsupported microphone plan');const current=await transport.snapshot();S.ready(current,plan.device_epoch,S.canonical(plan.device));
  const fresh=prepare(current,plan.channel,plan.configuration,plan.history);assert(same(fresh.expected,plan.expected)&&same(fresh.history,plan.history)&&fresh.review_key===plan.review_key&&fresh.session.review_key===plan.session.review_key&&same(fresh.session.categories,plan.session.categories),'Mic settings changed since preview; review again');
  const deadline=Date.now()+MAX_MS,result=await S.execute(plan.session,transport,{...options,cancelled:()=>Date.now()>=deadline||options.cancelled?.()});
  const final=await transport.snapshot();S.ready(final,plan.device_epoch,S.canonical(plan.device));
  assert(same(final.read_hydration.mic_emulations,plan.expected.mic)&&same(final.decoded_0x73.preamps,plan.expected.preamps)&&same(final.decoded_0x73.preamp_gains,plan.expected.gains)&&same(final.read_hydration.stereo_links.preamps,plan.expected.links),'Microphone final state differs; use saved recovery');
  return {...result,history:remember(plan.history,final.read_hydration.mic_emulations)};
 }
 return {families,model,features,polarPoints,enabled,available,polar,patternFor,patternLabel,supports,validateRow,remember,selection,prepare,execute,MAX_MS};
});
