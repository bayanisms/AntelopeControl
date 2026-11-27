/* Cached connection diagnostics and explicit bounded stock-control inspection. */
(function(root,factory){
 const api=factory();if(typeof module==='object')module.exports=api;else root.DeviceConnection=api.create(root);
})(typeof window==='object'?window:globalThis,function(){
 'use strict';
 const copy=value=>JSON.parse(JSON.stringify(value)),plain=value=>value!==null&&typeof value==='object'&&!Array.isArray(value);
 const text=value=>typeof value==='string'?value.slice(0,4096):'';
 const epoch=value=>typeof value==='string'&&/^(0|[1-9][0-9]{0,19})$/.test(value)&&BigInt(value)<=18446744073709551615n?value:null;
 const serial=value=>typeof value==='string'&&/^[A-Za-z0-9_-]{1,80}$/.test(value)&&value!=='unknown'?value:null;
 const assert=(condition,message)=>{if(!condition)throw Error(message);};
 const JOB_STATES=['running','loaded','absent','permission_denied','timeout','unavailable','malformed','oversized'];
 const PROCESS_STATES=['ready','permission_denied','timeout','unavailable','malformed','oversized'];
 const COMMANDS=['sudo /bin/launchctl bootout system/com.antelopeaudio.daemon','sudo /bin/launchctl bootstrap system /Library/LaunchDaemons/com.antelopeaudio.daemon.plist'];
 function validateInspection(value){
  const encoded=JSON.stringify(value);assert(typeof encoded==='string'&&new TextEncoder().encode(encoded).length<=65536,'Stock-control inspection exceeds its display budget');
  let nodes=0;const bounded=(v,depth=0)=>{assert(depth<=10&&++nodes<=4096,'Invalid stock-control inspection structure');if(v===null||typeof v==='boolean')return;if(typeof v==='number'){assert(Number.isFinite(v),'Invalid inspection number');return;}if(typeof v==='string'){assert(v.length<=4096,'Inspection text exceeds its display budget');return;}assert(plain(v)||Array.isArray(v),'Invalid inspection value');assert(Object.keys(v).length<=128,'Too many inspection records');for(const [k,child]of Object.entries(v)){assert(!['__proto__','constructor','prototype'].includes(k),'Invalid inspection key');bounded(child,depth+1);}};bounded(value);
  assert(plain(value)&&value.version===1&&value.read_only===true&&value.ownership_claim==='not_determined','Unsupported stock-control inspection');
  assert(typeof value.checked_at_ms==='string'&&/^(0|[1-9][0-9]{0,19})$/.test(value.checked_at_ms)&&BigInt(value.checked_at_ms)<=18446744073709551615n,'Invalid inspection time');
  assert(Number.isInteger(value.duration_ms)&&value.duration_ms>=0&&value.duration_ms<=10000,'Invalid inspection duration');
  const fileIdentity=value=>{assert(plain(value),'Invalid file identity');for(const key of ['device','inode','modified_ns'])assert(typeof value[key]==='string'&&/^(0|[1-9][0-9]*)$/.test(value[key]),'Invalid file identity');for(const key of ['uid','gid','mode','links','bytes'])assert(Number.isSafeInteger(value[key])&&value[key]>=0,'Invalid file identity');};
  for(const [key,label,role,path]of [['control','com.antelopeaudio.daemon','stock_control','/Library/LaunchDaemons/com.antelopeaudio.daemon.plist'],['driver','com.antelopeaudio.antelopedriverdaemon','audio_driver','/Library/LaunchDaemons/com.antelopeaudio.driverdaemon.plist']]){
   const job=value[key];assert(plain(job)&&job.label===label&&job.target==='system/'+label&&job.role===role&&JOB_STATES.includes(job.state)&&typeof job.identity_verified==='boolean'&&typeof job.detail==='string','Invalid fixed service inspection');
   assert(plain(job.configuration)&&job.configuration.path===path&&['verified','missing','unreadable','unsafe','unavailable'].includes(job.configuration.state)&&typeof job.configuration.detail==='string','Invalid service configuration inspection');
   assert(job.pid===null||Number.isInteger(job.pid)&&job.pid>0&&job.pid<=4294967295,'Invalid service process ID');
   assert(job.program===null||typeof job.program==='string'&&job.program.startsWith('/')&&!job.program.includes('\0'),'Invalid service program');
   if(job.configuration.identity!==null)fileIdentity(job.configuration.identity);
   if(job.executable!==null){assert(plain(job.executable)&&typeof job.executable.path==='string'&&job.executable.path.startsWith('/')&&['verified','missing','unreadable','unsafe','unavailable'].includes(job.executable.state)&&typeof job.executable.detail==='string','Invalid executable inspection');if(job.executable.identity!==null)fileIdentity(job.executable.identity);}
   if(job.identity_verified)assert(['running','loaded'].includes(job.state)&&job.configuration.state==='verified'&&job.configuration.identity!==null&&job.executable?.state==='verified'&&job.executable.identity!==null&&job.executable.path===job.program&&job.program!==null,'Unconfirmed service identity');
  }
  assert(plain(value.processes)&&PROCESS_STATES.includes(value.processes.state)&&Array.isArray(value.processes.recognized)&&value.processes.recognized.length<=32&&typeof value.processes.detail==='string','Invalid process inspection');
  for(const process of value.processes.recognized)assert(plain(process)&&Number.isInteger(process.pid)&&process.pid>0&&Number.isInteger(process.uid)&&process.uid>=0&&['stock_control','stock_panel','audio_driver'].includes(process.role)&&typeof process.program==='string'&&process.program.startsWith('/'),'Invalid recognized process');
  assert(Array.isArray(value.guidance)&&value.guidance.length<=16&&Array.isArray(value.limits)&&value.limits.length<=16&&value.limits.every(v=>typeof v==='string'),'Invalid inspection guidance');
  for(const row of value.guidance){assert(plain(row)&&typeof row.code==='string'&&/^[a-z0-9_]{1,80}$/.test(row.code)&&typeof row.message==='string'&&Array.isArray(row.commands)&&row.commands.length<=2,'Invalid inspection guidance');for(const command of row.commands)assert(COMMANDS.includes(command)&&value.control.identity_verified&&['running','loaded'].includes(value.control.state),'Unverified stock-control guidance command');}
  return copy(value);
 }
 function createModel({now=()=>Date.now(),maxAgeMs=5000}={}){
  assert(Number.isInteger(maxAgeMs)&&maxAgeMs>0&&maxAgeMs<=5000,'Invalid connection observation age limit');
  let current=null,revision=0,inspection=null,failure='',observedAt=null,inspectedAt=null,inspectionExpired=false;
  const scope=value=>JSON.stringify([value?.serial??null,value?.device_epoch??null,value?.connected??null,value?.mode??null,value?.daemon_phase??null,value?.ownership??null,value?.snapshot_available??null]);
  function projectedScope(payload){return scope({serial:serial(payload?.device?.serial),device_epoch:epoch(payload?.device_epoch),connected:payload?.device?.connected===true,mode:text(payload?.transport_mode),daemon_phase:text(payload?.daemon_lifecycle?.phase)||'unknown',ownership:text(payload?.daemon_lifecycle?.ownership)||null,snapshot_available:payload?.device_snapshot_available===true});}
  function observe(payload){
   if(!plain(payload)||!plain(payload.device)||epoch(payload.device_epoch)===null)return unavailable('Current connection details are unavailable');
   const r=payload.read_hydration,phase=text(r?.progress?.phase)||'unknown',errors=[];
   if(plain(r?.errors))for(const key of Object.keys(r.errors).sort().slice(0,64))if(typeof r.errors[key]==='string'&&r.errors[key])errors.push({target:text(key),message:text(r.errors[key])});
   const next={serial:serial(payload.device.serial),device_epoch:epoch(payload.device_epoch),connected:payload.device.connected===true,device_absent:payload.device.connected!==true&&payload.device.hydration_state==='device_absent',mode:text(payload.transport_mode),daemon_phase:text(payload.daemon_lifecycle?.phase)||'unknown',ownership:text(payload.daemon_lifecycle?.ownership)||null,daemon_error:text(payload.daemon_lifecycle?.error),device_error:text(payload.device_connection_error),snapshot_available:payload.device_snapshot_available===true,snapshot_error:text(payload.device_snapshot_error),main_ready:payload.state_authority?.main_status===true,hydration_phase:phase,hydration_current:r?.device_epoch===payload.device_epoch,hydration_errors:errors,retry_available:payload.device_retry_available===true,refresh_phase:text(payload.read_refresh?.phase),refresh_current:payload.read_refresh?.device_epoch===payload.device_epoch,refresh_retry_after_ms:Number.isSafeInteger(payload.read_refresh?.retry_after_ms)&&payload.read_refresh.retry_after_ms>=0?payload.read_refresh.retry_after_ms:null};
   if(scope(current)!==scope(next)||!current){revision++;inspection=null;inspectedAt=null;inspectionExpired=false;failure='';}current=next;observedAt=now();return state();
  }
  function unavailable(error='Connection details are unavailable'){revision++;current=null;observedAt=null;inspection=null;inspectedAt=null;inspectionExpired=false;failure=text(String(error));return state();}
  function state(){
   const age=observedAt===null?null:now()-observedAt,fresh=Boolean(current)&&Number.isFinite(age)&&age>=0&&age<=maxAgeMs,healthy=fresh&&['running','attached'].includes(current?.daemon_phase),connected=fresh&&current?.snapshot_available&&current?.connected===true;
   const inspectionAge=inspectedAt===null?null:now()-inspectedAt;
   if(inspection&&(!Number.isFinite(inspectionAge)||inspectionAge<0||inspectionAge>maxAgeMs)){inspection=null;inspectionExpired=true;}
   const complete=healthy&&connected&&current.main_ready&&current.hydration_current&&current.hydration_phase==='ready'&&current.hydration_errors.length===0;
   let summary='Connection details unavailable',guidance='Wait for a current app connection status, then review again.';
   if(fresh){
    if(!healthy){summary=['starting','recovering'].includes(current.daemon_phase)?'App service is connecting':'App service unavailable · interface state is unknown';guidance='The local app service and the interface are separate connections. Review the service status before changing hardware settings.';}
    else if(!current.snapshot_available){summary='App service ready · interface state unknown';guidance='The cached device snapshot is unavailable. This does not prove the USB interface is absent. Stock-control inspection is read-only and can still help review the connection.';}
    else if(!connected&&current.device_absent){summary='App service ready · interface not found';guidance='No Discrete 4 control interface is visible on USB. Connect the interface with a USB data cable and power it on.';}
    else if(!connected){summary='App service ready · interface unavailable';guidance='Check interface power and the USB data cable. A stock controller may also be using the interface; inspect stock control to review that possibility.';}
    else if(!complete){summary='Interface connected · live settings incomplete';guidance='Some device settings are not available yet. Review the read errors and use Refresh live state when the current read finishes.';}
    else{summary='Interface connected · live state ready';guidance='Live state is available. This review does not change hardware control permission.';}
   }
   const ownedDisconnected=fresh&&current.retry_available&&current.daemon_phase==='running'&&current.ownership==='owned'&&current.snapshot_available&&!current.connected&&current.device_epoch==='0'&&Boolean(current.device_error.trim());
   return {fresh,revision,age_ms:age,scope_key:scope(current),...(fresh?copy(current):{serial:null,device_epoch:null,connected:false,device_absent:false,daemon_phase:'unknown',ownership:null,device_error:'',daemon_error:'',snapshot_error:'',snapshot_available:false,hydration_phase:'unknown',hydration_errors:[]}),daemon_healthy:healthy,hydration_complete:complete,summary,guidance,error:failure,inspection:fresh&&inspection?copy(inspection):null,inspection_age_ms:inspectionAge,inspection_expired:inspectionExpired,can_retry:fresh&&(ownedDisconnected||['failed','stopped'].includes(current.daemon_phase)),can_refresh:fresh&&connected&&healthy&&current.hydration_current&&current.refresh_current&&current.refresh_retry_after_ms===0&&current.device_epoch!=='0'&&Boolean(current.serial)&&['read_only','device_control'].includes(current.mode)&&['ready','partial'].includes(current.hydration_phase)&&['ready','partial'].includes(current.refresh_phase)};
  }
  function inspected(report,expectedRevision){assert(expectedRevision===revision&&state().fresh,'Connection changed during stock-control inspection');inspection=validateInspection(report);inspectedAt=now();inspectionExpired=false;failure='';return state();}
  function failed(error,expectedRevision){if(expectedRevision===revision){inspection=null;inspectedAt=null;inspectionExpired=false;failure=text(String(error.message||error));}return state();}
  return {observe,unavailable,state,inspected,failed,matches:payload=>Boolean(current)&&projectedScope(payload)===scope(current)};
 }
 function create(root,{timeoutMs=5000,retryTimeoutMs=20000}={}){
  assert(Number.isInteger(timeoutMs)&&timeoutMs>0&&timeoutMs<=5000,'Invalid connection review timeout');
  assert(Number.isInteger(retryTimeoutMs)&&retryTimeoutMs>0&&retryTimeoutMs<=20000,'Invalid connection retry timeout');
  const model=createModel({now:()=>root.performance?.now?.()??Date.now()});let modal=null,reviewScope=null,reviewId=0,flight=null,restoreFocus=null,expiryTimer=null;
  function clearExpiry(){if(expiryTimer!==null)root.clearTimeout(expiryTimer);expiryTimer=null;}
  const closing=()=>Boolean(root.__closingSession||root.__sessionExitPending);
  const busy=()=>Boolean(root.__sessionBusy||root.acDevice?.connectionBusy?.());
  const native=()=>root.acDevice?.isNative===true;
  function checkFresh(){const value=root.acDevice?.connectionState?.();if(!value)model.unavailable('Current connection details are unavailable');else if(!model.matches(value))model.unavailable('The connection changed; wait for a fresh status and review again');return model.state();}
  function reason(kind){const s=model.state();if(!native())return 'Connection review requires the native app';if(closing())return 'Finish or cancel closing the app before reviewing the connection';if(busy())return 'Wait for the current device operation to finish';if(!s.fresh)return 'Current connection details are unavailable; wait for a fresh status';if(!modal||reviewScope!==s.scope_key)return 'The connection changed; open Review connection again';if(kind==='retry'&&!s.can_retry)return 'This connection cannot be retried here; inspect its current status';if(kind==='refresh'&&!s.can_refresh)return 'Wait for a connected interface and a completed read before refreshing';if(typeof root.acDevice?.[{inspect:'inspectStockControl',retry:'retryDaemonConnection',refresh:'refreshReads'}[kind]]!=='function')return 'This connection action is unavailable';return '';}
  function state(){const s=model.state();return {...s,open:Boolean(modal),busy:Boolean(flight),can_inspect:!reason('inspect')&&!flight,can_retry:!reason('retry')&&!flight,can_refresh:!reason('refresh')&&!flight};}
  const node=(tag,id,value,parent)=>{const el=root.document.createElement(tag);if(id)el.id=id;if(value!==undefined)el.textContent=value;if(parent)parent.appendChild(el);return el;};
  function render(){
   // The existing session-close dialog owns the foreground during app exit.
   // Removing this read-only view also invalidates any captured action result.
   if(closing()&&modal){reviewId++;reviewScope=null;restoreFocus=null;clearExpiry();modal.remove();modal=null;}
   const s=state(),status=root.document?.getElementById?.('deviceConnectionStatus'),review=root.document?.getElementById?.('deviceConnectionReview');
   if(status){status.textContent=s.summary;status.title=s.device_error||s.daemon_error||s.error;status.setAttribute('role','status');
    // The bar only appears when something is wrong; a healthy or still-starting connection stays quiet.
    const problem=native()&&s.fresh&&Boolean(s.error||s.device_error||s.daemon_error||s.snapshot_error||s.hydration_errors?.length||(!s.daemon_healthy&&s.daemon_phase!=='starting')||(s.daemon_healthy&&!(s.snapshot_available&&s.connected)));
    if(status.parentElement?.dataset)status.parentElement.dataset.alert=String(problem);}
   if(review){review.disabled=!native()||closing()||busy()||Boolean(flight);review.setAttribute('aria-disabled',String(review.disabled));review.title=review.disabled?'Wait for the current operation to finish':'Review app service, interface and stock control separately';}
   if(!modal){if(!closing()&&restoreFocus?.isConnected&&!restoreFocus.disabled){restoreFocus.focus();restoreFocus=null;}return s;}
   if(s.inspection&&expiryTimer===null)expiryTimer=root.setTimeout(()=>{expiryTimer=null;render();},Math.max(1,5001-s.inspection_age_ms));
   root.document.getElementById('deviceConnectionDaemon').textContent=s.daemon_healthy?'App service: ready':`App service: ${s.daemon_phase}`;
   root.document.getElementById('deviceConnectionDevice').textContent=`Interface: ${!s.snapshot_available?'unknown':s.connected?'connected':s.device_absent?'not found':'unavailable'}${s.serial?' · '+s.serial:''}${s.device_epoch?' · connection '+s.device_epoch:''}`;
   root.document.getElementById('deviceConnectionError').textContent=[s.device_error&&'Interface message: '+s.device_error,s.snapshot_error&&'Cached state message: '+s.snapshot_error,s.daemon_error&&'App service message: '+s.daemon_error,s.error].filter(Boolean).join('\n');
   root.document.getElementById('deviceConnectionHydrationErrors').textContent=s.hydration_errors.map(row=>`${row.target}: ${row.message}`).join('\n');
   root.document.getElementById('deviceConnectionGuidance').textContent=reviewScope===s.scope_key?s.guidance:'The connection changed. Close this review and open it again for the current interface.';
   const body=root.document.getElementById('deviceConnectionStockDetails');body.replaceChildren();
   if(s.inspection&&reviewScope===s.scope_key){const v=s.inspection;node('p',null,`Stock control checked ${Math.floor(s.inspection_age_ms/1000)} seconds ago.`,body);node('p',null,`Stock control: ${v.control.state}. ${v.control.detail}`,body);node('p',null,`Audio driver: ${v.driver.state}. This review leaves the audio driver unchanged.`,body);
    if(['running','loaded'].includes(v.control.state)||v.processes.recognized.some(row=>['stock_control','stock_panel'].includes(row.role)))node('p',null,'A stock controller may be present. This is not proof that it owns the interface or caused a read error.',body);
    if(!['running','loaded','absent'].includes(v.control.state))node('p',null,'Stock control absence is unknown because its status could not be checked.',body);
    node('p',null,`Process check: ${v.processes.state}. ${v.processes.detail}`,body);
    for(const row of v.guidance){node('p',null,row.message,body);if(row.commands.length){node('p',null,'Manual Terminal steps for review. This app does not run them.',body);node('pre',null,row.commands.join('\n'),body);}}
    for(const limit of v.limits)node('p',null,limit,body);
   }else node('p',null,flight?.kind==='inspect'?'Checking stock control…':s.inspection_expired?`Stock control was last checked ${Math.max(0,Math.floor(s.inspection_age_ms/1000))} seconds ago. Inspect again to review its current state.`:'Stock control has not been inspected for this connection.',body);
   for(const [id,allowed]of [['deviceConnectionInspect',s.can_inspect],['deviceConnectionRetry',s.can_retry],['deviceConnectionRefresh',s.can_refresh]]){const button=root.document.getElementById(id);button.disabled=!allowed;button.setAttribute('aria-disabled',String(button.disabled));}
   return s;
  }
  function observe(payload){model.observe(payload);if(!model.state().inspection)clearExpiry();return render();}
  function unavailable(error){model.unavailable(error);clearExpiry();return render();}
  function close(){reviewId++;reviewScope=null;clearExpiry();if(modal){restoreFocus=root.document.getElementById('deviceConnectionReview');modal.remove();}modal=null;render();}
  function review(){
   assert(native(),'Connection review requires the native app');assert(!closing()&&!busy()&&!flight,'Wait for the current device operation to finish');
   const s=checkFresh();close();restoreFocus=null;reviewScope=s.scope_key;reviewId++;
   modal=node('div','deviceConnectionModal');modal.setAttribute('data-no-device-write','');modal.style.cssText='position:fixed;inset:0;z-index:10002;background:#000a;display:grid;place-items:center';
   const dialog=node('section',null,undefined,modal);dialog.setAttribute('role','dialog');dialog.setAttribute('aria-modal','true');dialog.setAttribute('aria-labelledby','deviceConnectionTitle');dialog.style.cssText='max-width:700px;max-height:85vh;overflow:auto;padding:24px;background:var(--surface);color:var(--fg);border:1px solid var(--border);border-radius:8px;white-space:pre-wrap;overflow-wrap:anywhere';
   node('h2','deviceConnectionTitle','Review connection',dialog);for(const id of ['deviceConnectionDaemon','deviceConnectionDevice','deviceConnectionError','deviceConnectionHydrationErrors','deviceConnectionGuidance'])node(id.endsWith('Errors')?'pre':'p',id,'',dialog);
   node('div','deviceConnectionStockDetails','',dialog);
   for(const [id,label,handler]of [['deviceConnectionInspect','Inspect stock control',inspect],['deviceConnectionRetry','Retry app connection',retry],['deviceConnectionRefresh','Refresh live state',refresh],['deviceConnectionClose','Close',close]]){const button=node('button',id,label,dialog),opened=reviewId;button.type='button';button.onclick=()=>{if(opened!==reviewId)return;try{const result=handler();result?.catch?.(()=>{});}catch(error){model.failed(error,model.state().revision);render();}};}
   modal.addEventListener('keydown',event=>{if(event.key==='Escape'){event.preventDefault();close();}else if(event.key==='Tab'){const choices=[...dialog.querySelectorAll('button:not([disabled])')],first=choices[0],last=choices.at(-1),active=root.document.activeElement;if(choices.length&&(event.shiftKey&&(active===first||!dialog.contains(active))||!event.shiftKey&&(active===last||!dialog.contains(active)))){event.preventDefault();(event.shiftKey?last:first).focus();}}});root.document.body.appendChild(modal);render();root.document.getElementById('deviceConnectionClose')?.focus();return state();
  }
  function run(kind){
   if(flight){if(flight.kind===kind)return flight.promise;return Promise.reject(Error('Wait for the current connection action to finish'));}
   const before=model.state();checkFresh();let why=reason(kind);if(before.scope_key!==model.state().scope_key)why='The connection changed; open Review connection again';if(why)return Promise.reject(Error(why));
   const expected=model.state().revision,opened=reviewId,scope=reviewScope;let timer;if(kind==='inspect'){clearExpiry();model.failed('',expected);}
   const entry={kind,promise:null};
   const task=Promise.resolve().then(async()=>{
    try{
     const name={inspect:'inspectStockControl',retry:'retryDaemonConnection',refresh:'refreshReads'}[kind];
     const budget=kind==='retry'?retryTimeoutMs:timeoutMs;
     const result=await Promise.race([Promise.resolve().then(()=>root.acDevice[name]()),new Promise((_,reject)=>{timer=root.setTimeout(()=>reject(Error('Connection action timed out; review again before retrying')),budget);})]);
     checkFresh();assert(opened===reviewId&&modal&&scope===reviewScope&&(kind==='retry'||model.state().revision===expected)&&model.state().fresh&&!closing()&&!busy(),'Connection changed or review closed during the request; review again');
     if(kind==='inspect'){model.inspected(result,expected);expiryTimer=root.setTimeout(()=>{expiryTimer=null;render();},5001);}return result;
    }catch(error){if(opened===reviewId&&scope===reviewScope)model.failed(error,expected);throw error;}
    finally{if(timer!==undefined)root.clearTimeout(timer);if(flight===entry)flight=null;render();}
   });entry.promise=task;flight=entry;render();return task;
  }
  function inspect(){return run('inspect');}function retry(){return run('retry');}function refresh(){return run('refresh');}
  root.document?.addEventListener?.('DOMContentLoaded',()=>render());
  return {observe,unavailable,review,render,state,inspect,retry,refresh,close};
 }
 return {createModel,validateInspection,create};
});
