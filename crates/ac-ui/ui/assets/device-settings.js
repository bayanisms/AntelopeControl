/* Stock device settings with exact epoch, reviewed changes and saved recovery. */
(function(root,factory){const common=typeof module==='object';const api=factory(common?require('./session-workflows.js'):root.SessionWorkflows,common?require('./session-document.js'):root.SessionDocument,common?require('./device-settings-catalog.js'):root.DeviceSettingsCatalog);if(common)module.exports=api;else root.DeviceSettings=api;})(typeof window==='object'?window:globalThis,function(S,D,C){
 'use strict';const copy=S.clone,same=(a,b)=>S.canonical(a)===S.canonical(b),assert=(v,m)=>{if(!v)throw Error(m);},MAX_MS=60000;
 const integer=(v,lo,hi,label)=>{assert(Number.isInteger(v)&&v>=lo&&v<=hi,`Invalid ${label}`);return v;};
 function view(s){const c=s.decoded_0x73||{};return {rate:c.base_index,source:c.sync_source,brightness:c.brightness,panning:s.read_hydration?.panning_law};}
 function clockEditable(s){const c=s.decoded_0x73||{};return c.sync_source!==5||([0,false].includes(c.locked)&&[0,false].includes(c.comp_present));}
 function validate(v){integer(v.rate,0,C.rates.length-1,'sample rate');integer(v.source,0,C.clocks.length-1,'clock source');integer(v.brightness,0,255,'observed brightness');integer(v.panning,0,C.panning.length-1,'panning law');return v;}
 function prepare(snapshot,proposal){
  S.ready(snapshot);S.bounded(proposal);assert(proposal&&typeof proposal==='object'&&!Array.isArray(proposal)&&Object.keys(proposal).every(k=>['rate','source','brightness','panning'].includes(k)),'Unsupported device setting');
  const before=validate(view(snapshot)),target={...before,...proposal};validate(target);
  if(Object.hasOwn(proposal,'brightness'))integer(proposal.brightness,C.brightness.minimum,C.brightness.maximum,'brightness');
  assert(!Object.hasOwn(proposal,'source')||proposal.source===before.source||clockEditable(snapshot),'USB clock is in use; stop the computer audio stream before changing clock source');
  assert(!Object.hasOwn(proposal,'rate')||proposal.rate===before.rate||target.source===0,'Select Internal before editing sample rate');
  const saved=D.capture(snapshot,'Device settings changes');saved.observed={cyclic:{}};
  for(const [key,field]of [['rate','base_index'],['source','sync_source'],['brightness','brightness']])if(Object.hasOwn(proposal,key))saved.observed.cyclic[field]=proposal[key];
  if(Object.hasOwn(proposal,'panning'))saved.observed.panning_law=proposal.panning;
  const session=S.prepare(saved,snapshot,['clock','settings']);assert(session.operations.length<=4,'Device settings operation budget exceeded');
  return {version:1,device_epoch:snapshot.device_epoch,device:copy(snapshot.device),proposal:copy(proposal),before,session};
 }
 async function execute(plan,transport,options={}){
  S.bounded({...plan,session:null});D.validate(plan.session?.saved);S.bounded(plan.session.operations);assert(typeof plan.session.review_key==='string'&&plan.session.review_key.length<=65536,'Settings preview exceeds budget');plan=copy(plan);assert(plan.version===1,'Unsupported settings plan');
  const initial=await transport.snapshot();S.ready(initial,plan.device_epoch,S.canonical(plan.device));const fresh=prepare(initial,plan.proposal);assert(same(fresh.before,plan.before)&&same(fresh.session.operations,plan.session.operations)&&fresh.session.review_key===plan.session.review_key&&same(fresh.session.categories,plan.session.categories)&&same(fresh.session.saved.observed,plan.session.saved.observed),'Device settings changed since preview; review again');
  let expected=copy(plan.before);const deadline=Date.now()+MAX_MS;
  const check=s=>{S.ready(s,plan.device_epoch,S.canonical(plan.device));assert(same(view(s),expected),'Device settings changed; review saved recovery');return s;};
  const guarded={...transport,snapshot:async()=>check(await transport.snapshot()),control:async(intent,epoch)=>{
   check(await transport.snapshot());const receipt=await transport.control(intent,epoch);assert(receipt.transmitted&&receipt.state_committed&&receipt.device_epoch===epoch,'Unconfirmed settings write');const after=await transport.snapshot();S.ready(after,plan.device_epoch,S.canonical(plan.device));const next=validate(view(after));
   if(intent.type==='set_sync_source'){expected.source=intent.index;expected.rate=next.rate;}
   else if(intent.type==='set_sample_rate')expected.rate=intent.index;
   else if(intent.type==='set_panning_law')expected.panning=intent.panning;
   else if(intent.type==='set_brightness'){assert(Math.abs(next.brightness-intent.value)<=1,'Unexpected brightness readback');expected.brightness=next.brightness;}
   else throw Error('Unexpected settings command');
   check(after);return receipt;
  }};
  const result=await S.execute(fresh.session,guarded,{...options,cancelled:()=>Date.now()>=deadline||options.cancelled?.()});check(await transport.snapshot());return result;
 }
 function label(key,value){return key==='rate'?(C.rates[value]===undefined?`Stored ${value}`:`${C.rates[value]/1000} kHz`):key==='source'?(C.clocks[value]??`Stored ${value}`):key==='panning'?(C.panning[value]??`Stored ${value}`):String(value);}
 return {catalog:C,view,validate,clockEditable,prepare,execute,label,MAX_MS};
});
