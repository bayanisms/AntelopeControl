/* First observed routing for reviewed recovery. Cached observations only. */
(function(root,factory){
 if(typeof module==='object')module.exports={create:environment=>factory(environment,require('./session-document.js'),require('./session-catalog.js'))};
 else root.StartupRouting=factory(root,root.SessionDocument,root.SessionCatalog);
})(typeof window==='object'?window:globalThis,function(root,D,C){
 'use strict';
 const copy=value=>JSON.parse(JSON.stringify(value)),plain=value=>value!==null&&typeof value==='object'&&!Array.isArray(value);
 const serial=value=>typeof value==='string'&&/^[A-Za-z0-9_-]{1,80}$/.test(value)&&value!=='unknown'?value:null;
 const epoch=value=>typeof value==='string'&&/^[1-9][0-9]{0,19}$/.test(value)&&BigInt(value)<=18446744073709551615n?value:null;
 const groups=C.routing.destination_groups,bankKeys=groups.map(group=>String(group.wire_index));
 let baseline=null,knownSerial=null,current=null,generation=0,reviewing=false,captureReason='Waiting for complete startup routing';
 function fixture(snapshot){return [snapshot?.fixture_origin,snapshot?.read_fixture_origin,snapshot?.read_hydration?.fixture_origin].some(value=>value!==undefined&&value!==null);}
 function complete(snapshot,token){
  const read=snapshot?.read_hydration,banks=read?.routing_banks;
  if(read?.device_epoch!==token||read?.progress?.phase!=='ready'||!plain(banks)||Object.keys(banks).length!==bankKeys.length||Object.keys(banks).some(key=>!bankKeys.includes(key)))return false;
  if(Object.entries(read.errors||{}).some(([key,value])=>/routing/i.test(key)&&value))return false;
  for(const group of groups){
   const rows=banks[group.wire_index];if(!Array.isArray(rows)||rows.length!==64)return false;
   for(const [index,row]of rows.entries()){
    if(!plain(row)||Object.keys(row).length!==2||!['in_periph_id','in_chann'].every(key=>Number.isInteger(row[key])&&row[key]>=0&&row[key]<=255))return false;
    // Only configured destination entries need a known physical source. GET
    // tails stay exact observations and are never invented or zero-filled.
    if(index<group.channels.length&&!C.routing.source_groups[row.in_periph_id]?.channels?.[row.in_chann])return false;
   }
  }
  return true;
 }
 function reason(){
  if(!root.acDevice?.isNative)return 'Startup routing review requires the native app';
  if(!baseline)return captureReason;
  if(!current?.live||!current.connected)return 'Connect the interface to review its startup routing';
  if(current.serial!==baseline.source.device.serial||root.__deviceSerial!==current.serial||root.state?.device_epoch!==current.epoch)return 'The current interface changed; wait for its routing state';
  if(current.mode!=='device_control'||!current.writes||!root.__deviceControlReady)return 'Enable hardware controls before reviewing startup routing';
  if(!current.complete)return 'Wait for complete current routing before reviewing startup routing';
  if(root.__closingSession||root.__sessionExitPending)return 'Finish or cancel closing the app before reviewing startup routing';
  if(root.__sessionBusy||reviewing)return 'Wait for the current session operation to finish';
  if(typeof root.SessionPanel?.reviewRouting!=='function')return 'Session review is unavailable';
  return '';
 }
 function state(){const why=reason();return {device_serial:knownSerial,baseline_serial:baseline?.source.device.serial||null,baseline_epoch:baseline?.source.device_epoch||null,current_serial:current?.serial||null,current_epoch:current?.epoch||null,has_baseline:Boolean(baseline),bank_count:baseline?bankKeys.length:0,connected:Boolean(current?.connected&&current.live),can_review:why==='',reviewing,reason:why};}
 function render(){
  const button=root.document?.getElementById?.('startupRoutingRestore');if(!button)return state();
  const value=state(),native=Boolean(root.acDevice?.isNative);button.disabled=native&&!value.can_review;
  button.setAttribute?.('aria-disabled',String(button.disabled));button.title=native?(value.reason||'Review the first observed routing before applying it'):'Restore the demo startup routing';
  return value;
 }
 function observe(snapshot){
  const nextSerial=serial(snapshot?.device?.serial),token=epoch(snapshot?.device_epoch),connected=snapshot?.connected===true;
  if(nextSerial&&nextSerial!==knownSerial){knownSerial=nextSerial;baseline=null;captureReason='Waiting for complete startup routing';generation++;}
  const live=Boolean(nextSerial&&token&&connected&&!fixture(snapshot)&&['read_only','device_control'].includes(snapshot?.transport_mode));
  const next={serial:nextSerial,epoch:token,connected,live,mode:snapshot?.transport_mode,writes:snapshot?.writes_enabled===true,complete:live&&complete(snapshot,token)};
  if(!current||current.serial!==next.serial||current.epoch!==next.epoch||current.connected!==next.connected||current.live!==next.live)generation++;
  current=next;
  if(!baseline&&next.complete){
   try{
    // Capture only the verified routing domain, so unrelated processor or
    // local metadata failures cannot fabricate or erase a routing baseline.
    const input={connected:true,device:copy(snapshot.device),device_epoch:token,transport_mode:snapshot.transport_mode,
     read_hydration:{device_epoch:token,routing_banks:copy(snapshot.read_hydration.routing_banks),errors:{}}};
    const document=D.capture(input,'Startup routing');
    if(Object.keys(document.observed).length!==1||!document.observed.routing_banks)throw Error('Routing-only capture is unavailable');
    baseline=copy(document);captureReason='';
   }catch(error){captureReason='Startup routing unavailable: '+String(error.message||error);}
  }
  return render();
 }
 async function review(){
  const why=reason();if(why)throw Error(why);
  const expected=generation,deviceSerial=current.serial,token=current.epoch,document=copy(baseline);reviewing=true;render();
  try{
   const result=await root.SessionPanel.reviewRouting(document);
   if(generation!==expected||current?.serial!==deviceSerial||current?.epoch!==token||!current.live||root.__deviceSerial!==deviceSerial||root.state?.device_epoch!==token)throw Error('Interface changed while preparing startup routing; review it again');
   return result;
  }finally{reviewing=false;render();}
 }
 root.document?.addEventListener?.('DOMContentLoaded',()=>render());
 return {observe,review,render,state};
});
