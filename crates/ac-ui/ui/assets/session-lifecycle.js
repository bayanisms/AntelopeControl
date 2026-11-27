/* Local session history and close recovery. Snapshot reads are cached RPC only. */
(function(){
 'use strict';
 const A=window.SessionActivity,D=window.SessionDocument,W=window.SessionWorkflows;
 const model=A.createModel(),get=id=>document.getElementById(id),copy=W.clone;
 window.__sessionActivityReady=false;
 let writeRevision='0',nativeActivity=null,unconfirmedControl=false,daemonActivity=null,daemonObservationValid=false,daemonUncertaintyKnown=false;
 const exactU64=value=>typeof value==='string'&&/^(0|[1-9][0-9]{0,19})$/.test(value)&&BigInt(value)<=18446744073709551615n;
 function readDaemonActivity(value){
  const fields=['daemon_instance_id','mutation_revision','unsettled_mutations','uncertain_since_revision'];
  if(!value||typeof value!=='object'||Array.isArray(value)||Object.keys(value).length!==fields.length||Object.keys(value).some(key=>!fields.includes(key))||typeof value.daemon_instance_id!=='string'||!/^[0-9a-f]{32}$/.test(value.daemon_instance_id)||!exactU64(value.mutation_revision)||!exactU64(value.unsettled_mutations)||BigInt(value.unsettled_mutations)>BigInt(value.mutation_revision)||(value.uncertain_since_revision!==null&&(!exactU64(value.uncertain_since_revision)||value.uncertain_since_revision==='0'||BigInt(value.uncertain_since_revision)>BigInt(value.mutation_revision))))throw Error('Invalid daemon session activity');
  if(daemonActivity?.daemon_instance_id===value.daemon_instance_id&&(BigInt(value.mutation_revision)<BigInt(daemonActivity.mutation_revision)||(daemonActivity.uncertain_since_revision!==null&&(value.uncertain_since_revision===null||BigInt(value.uncertain_since_revision)>BigInt(daemonActivity.uncertain_since_revision)))))throw Error('Daemon session activity moved backwards');
  return copy(value);
 }
 const daemonPending=()=>daemonActivity!==null&&daemonActivity.unsettled_mutations!=='0';
 const daemonUncertain=()=>daemonUncertaintyKnown;
 function requireSettledDaemon(){
  if(daemonPending())throw Error('Waiting for plugin or device changes to finish before saving session recovery.');
  if(daemonUncertain())throw Error('A plugin or device change is still unconfirmed. This uncertainty is retained across connections, so session recovery is blocked.');
  if(!daemonObservationValid)throw Error('Current device changes could not be confirmed. Read session state again before saving recovery.');
 }
 const retiredRequests=new Set();
 function retire(token){retiredRequests.add(token);if(retiredRequests.size>128)retiredRequests.delete(retiredRequests.values().next().value);}
 function bounded(action,label){return new Promise((resolve,reject)=>{const timer=setTimeout(()=>reject(Error(label+' timed out')),5000);Promise.resolve().then(action).then(value=>{clearTimeout(timer);resolve(value);},error=>{clearTimeout(timer);reject(error);});});}
 let library=null,librarySerial=null,libraryGeneration=0,libraryRead=null,refreshRead=null,lastPoll=-Infinity,published=null,closeReady=false,closing=null,selected=null,initialized=false,pollError=null;
 const now=()=>{const value=window.performance?.now?.();return Number.isFinite(value)?value:Date.now();};
 const message=value=>{if(get('sessionStatus'))get('sessionStatus').textContent=value;};
 function transport(close=null){return {load:serial=>window.acDevice.loadSessionLibrary(serial),saveLast:(serial,expected,value)=>window.acDevice.saveLastSession(serial,expected,value,close),remember:(serial,path)=>window.acDevice.rememberSessionFile(serial,path),readRecent:(serial,path)=>window.acDevice.readRecentSession(serial,path)};}
 const client=A.createClient(transport());
 function scope(){return {serial:window.__deviceSerial,epoch:window.state?.device_epoch};}
 function sameScope(a,b){return a.serial===b.serial&&a.epoch===b.epoch;}
 function adopt(value,serial,generation){
  if(serial!==librarySerial||generation!==libraryGeneration)throw Error('Session-library interface changed');
  if(library&&BigInt(value.revision)<BigInt(library.revision))return copy(library);
  library=value;render();return copy(value);
 }
 async function readLibrary(serial){
  if(serial!==librarySerial){librarySerial=serial;libraryGeneration++;library=null;libraryRead=null;}
  if(libraryRead)return libraryRead;
  const generation=libraryGeneration,pending=client.load(serial).then(value=>adopt(value,serial,generation)).finally(()=>{if(libraryRead===pending)libraryRead=null;});libraryRead=pending;return pending;
 }
 function activity(){const state=model.state(),comparable=Boolean(daemonObservationValid&&!daemonPending()&&!daemonUncertain()&&state.available&&!state.unknown&&!unconfirmedControl),deviceEpoch=state.device_epoch||state.last_observation_epoch;
  const latched=nativeActivity?.serial===state.device_serial&&nativeActivity.device_epoch===deviceEpoch&&nativeActivity.write_revision===writeRevision&&nativeActivity.dirty;
  return {serial:state.device_serial,device_epoch:deviceEpoch,revision:String(state.revision),write_revision:writeRevision,dirty:!daemonObservationValid||daemonPending()||daemonUncertain()||unconfirmedControl||state.dirty===true||Boolean(!comparable&&latched),comparable};}
 function acceptActivity(value,requested){
  if(!value||typeof value.dirty!=='boolean'||typeof value.comparable!=='boolean'||value.comparable&&!requested.comparable||['serial','device_epoch','revision','write_revision'].some(key=>value[key]!==requested[key]))throw Error('Native session activity was not confirmed');
  nativeActivity=value;if(requested.comparable&&!value.comparable||!requested.dirty&&value.dirty)daemonObservationValid=false;return value;
 }
 async function publish(){
  const value=activity();if(!closeReady||!value.serial||!value.device_epoch||value.device_epoch==='0')return;
  const key=JSON.stringify(value);if(key===published)return;
  acceptActivity(await bounded(()=>window.acDevice.setSessionActivity(value),'Session activity'),value);published=key;render();
 }
 // Keeps the meter rotation off the device from before an observation until
 // its verdict is published, so a rotation cannot pass for a session edit.
 async function meterQuiet(action){const hold=window.acDevice?.holdMeterBank?.();try{await bounded(()=>hold?.idle,'Meter rotation');return await action();}finally{hold?.release();}}
 function render(){
  if(get('sessionOpen'))get('sessionOpen').disabled=!window.acDevice?.isNative;
  const state=model.state(),label=get('sessionActivity'),current=activity(),details=[];
  if(daemonPending())details.push('Waiting for plugin or device changes to finish');
  if(daemonUncertain())details.push('Unconfirmed changes retained across connections');else if(unconfirmedControl)details.push('Reconnect to confirm state after a failed control');else if(!daemonObservationValid)details.push(pollError?`Device changes unavailable (${pollError})`:'Device changes unavailable');else if(state.unknown)details.push('Some settings unavailable');
  if(label)label.textContent=`${state.name||'Unnamed session'} · ${current.dirty?'Unsaved changes':current.comparable?'No unsaved changes':'Waiting for comparable state'}${details.map(value=>' · '+value).join('')}`;
  if(get('sessionLast'))get('sessionLast').disabled=!library?.last_session;
  const recent=get('sessionRecent');if(recent){const key=JSON.stringify([librarySerial,library?.revision]);if(recent.dataset.library!==key){const value=recent.value;recent.replaceChildren();for(const entry of library?.recent||[]){const option=document.createElement('option');option.value=entry.path;option.textContent=entry.name;option.title=entry.path;recent.appendChild(option);}if((library?.recent||[]).some(e=>e.path===value))recent.value=value;recent.dataset.library=key;}recent.disabled=!library?.recent.length;}
  if(get('sessionRecentOpen'))get('sessionRecentOpen').disabled=!library?.recent.length;
  if(get('sessionSaveAs'))get('sessionSaveAs').disabled=!selected||!window.acDevice?.isNative;
 }
 async function refresh({fresh=false}={}){
  if(!window.acDevice?.isNative)return model.state();
  if(refreshRead){await refreshRead;if(!fresh)return model.state();}
  const before=scope();if(!before.serial||!before.epoch||before.epoch==='0'){daemonObservationValid=false;window.__sessionActivityReady=false;model.unavailable();render();await publish();return model.state();}
  const previous=model.state();if(previous.device_serial!==before.serial||previous.device_epoch!==before.epoch){window.__sessionActivityReady=false;nativeActivity=null;published=null;unconfirmedControl=false;daemonObservationValid=false;}
  model.bind(before.serial,before.epoch);
  const hold=window.acDevice.holdMeterBank?.();
  const pending=(async()=>{
   try{await bounded(()=>hold?.idle,'Meter rotation');const result=await bounded(()=>window.acDevice.sessionActivitySnapshot(),'Session observation');if(!sameScope(before,scope()))throw Error('Interface changed while reading session activity');
    if(!exactU64(result?.write_revision))throw Error('Invalid session change revision');
    if(typeof result.unconfirmed_control!=='boolean')throw Error('Invalid session control status');
    if(!result.snapshot||typeof result.snapshot.connected!=='boolean'||result.snapshot.connected&&(result.snapshot.device_epoch!==before.epoch||result.snapshot.device?.serial!==before.serial))throw Error('Invalid session observation identity');
    const summary=readDaemonActivity(result.daemon_activity);
    if(result.snapshot.connected&&(summary.unsettled_mutations!=='0'||summary.uncertain_since_revision!==null||result.unconfirmed_control))D.capture(result.snapshot,model.state().name||'Scene 1');
    writeRevision=result.write_revision;daemonActivity=summary;daemonUncertaintyKnown||=summary.uncertain_since_revision!==null;unconfirmedControl=result.unconfirmed_control;daemonObservationValid=true;pollError=null;
    if(!result.snapshot.connected)model.unavailable();else if(!daemonPending()&&!daemonUncertain()&&!unconfirmedControl)model.observe(result.snapshot);
    window.StartupRouting?.observe(result.snapshot);render();await publish();window.__sessionActivityReady=closeReady&&result.snapshot.connected;hold?.release();
    try{await readLibrary(before.serial);}catch(error){if(get('sessionLibraryStatus'))get('sessionLibraryStatus').textContent='Saved sessions unavailable: '+error.message;}
    return model.state();}
   catch(error){if(sameScope(before,scope())){daemonObservationValid=false;window.__sessionActivityReady=false;model.unavailable();render();await publish();}throw error;}
   finally{hold?.release();if(refreshRead===pending)refreshRead=null;}
  })();refreshRead=pending;return pending;
 }
 function poll(){if(closing||window.__sessionExitPending||!window.acDevice?.isNative)return;const current=scope(),state=model.state(),changed=current.serial&&current.epoch&&(current.serial!==state.device_serial||current.epoch!==state.device_epoch);if(!changed&&now()-lastPoll<1000)return;lastPoll=now();refresh().catch(error=>{if(sameScope(current,scope())){pollError=String(error?.message||error);render();}});}
 // A background poll failure is shown on the activity label, never on the shared status line a user action owns.
 function select(document,name=null){selected={document:W.validate(document),name:name||document.name||'Discrete4 session'};render();}
 async function remember(document,path){
  const serial=document.format?document.source.device.serial:model.state().device_serial;if(!serial)return null;
  try{const value=await client.remember(serial,path);if(serial===librarySerial)adopt(value,serial,libraryGeneration);return null;}catch(error){return `Recent files could not be updated: ${error.message||error}`;}
 }
 async function fileSaved(document,path){
  let warning=await remember(document,path);
  try{await meterQuiet(async()=>{await refresh({fresh:true});const name=path.split('/').pop().slice(0,120);
   requireSettledDaemon();
   if(unconfirmedControl)throw Error('Reconnect to confirm state after a failed control');
   if(document.format)model.markSaved(document,name);
   else{const checkpoint=model.checkpoint(name);if(W.canonical(checkpoint.stock_document)===W.canonical(document)){const before=await readLibrary(checkpoint.observation.source.device.serial),saved=await client.saveLast(before,checkpoint);adopt(saved,librarySerial,libraryGeneration);model.markSaved(checkpoint.observation,name);}}
   render();await publish();});}
  catch(error){warning=[warning,'The file was saved; current session activity could not be updated: '+error.message].filter(Boolean).join(' ');}
  return {warning};
 }
 async function fileOpened(result){
  if(!result)return false;window.SessionPanel.load(result.document);select(result.document,result.name);if(get('sessionName'))get('sessionName').value=result.name;
  const warning=await remember(result.document,result.path);message(`Session opened for review. ${warning||'Preview recall to review device changes.'}`);return true;
 }
 async function openFile(){return fileOpened(await window.acDevice.openSessionDocument());}
 async function saveAs(){
  if(!selected)throw Error('Capture or open a session first');const document=selected.document,path=await window.acDevice.saveSessionDocument(W.serialize(document),get('sessionName')?.value.trim()||selected.name);
  if(!path)return null;const result=await fileSaved(document,path);message(`Session saved to ${path}.${result.warning?' '+result.warning:''}`);return path;
 }
 async function recentFile(){const path=get('sessionRecent')?.value;if(!path)throw Error('Choose a recent session');const serial=librarySerial,generation=libraryGeneration,result=await client.readRecent(serial,path);if(serial!==librarySerial||generation!==libraryGeneration)throw Error('Interface changed while opening a recent session');return fileOpened(result);}
 async function lastSession(){const serial=librarySerial;await readLibrary(serial);if(!library.last_session)throw Error('No previous session recovery is saved');window.SessionPanel.load(copy(library.last_session.observation));select(library.last_session.observation,library.last_session.name);message('Previous session selected for review. Preview recall before applying it.');}
 async function applied(name){try{await meterQuiet(async()=>{await refresh({fresh:true});requireSettledDaemon();if(unconfirmedControl)throw Error('Reconnect to confirm state after a failed control');const value=model.checkpoint(name||selected?.name||'Discrete4 session');model.markRecalled(value.observation,value.name);render();await publish();});return null;}catch(error){return 'Session activity could not be updated: '+error.message;}}
 const currentClose=token=>closing?.request_id===token;
 function knownDirty(){return Boolean(model.state().dirty===true||nativeActivity?.dirty||unconfirmedControl||daemonUncertain()||daemonPending());}
 async function prepareCloseSnapshot(token){
  if(!currentClose(token))throw Error('Close cancelled');
  if(refreshRead)await refreshRead;
  const result=await bounded(()=>window.acDevice.prepareSessionCloseSnapshot(token),'Preparing close');
  if(!currentClose(token))throw Error('Close cancelled');
  if(!result||!exactU64(result.write_revision)||typeof result.unconfirmed_control!=='boolean'||!['owned','attached','absent'].includes(result.close_ownership)||!Object.hasOwn(result,'snapshot')||!Object.hasOwn(result,'daemon_activity')||!Object.hasOwn(result,'close_capture_id')||(result.close_capture_id!==null&&(typeof result.close_capture_id!=='string'||!/^[0-9a-f]{32}$/.test(result.close_capture_id))))throw Error('Invalid native close observation');
  closing.knownDirty ||= knownDirty();closing.ownership=result.close_ownership;closing.capture_id=result.close_capture_id;
  writeRevision=result.write_revision;unconfirmedControl=result.unconfirmed_control;
  if(result.snapshot===null){
   if(result.daemon_activity!==null||result.close_ownership==='owned')throw Error('Invalid unavailable close observation');
   daemonObservationValid=false;window.__sessionActivityReady=false;model.unavailable();closing.captureAvailable=false;closing.knownDirty ||= unconfirmedControl;render();return null;
  }
  const snapshot=result.snapshot;
  if(!snapshot||typeof snapshot.connected!=='boolean')throw Error('Invalid native close snapshot');
  const summary=readDaemonActivity(result.daemon_activity);
  if(snapshot.connected){
   if(typeof snapshot.device?.serial!=='string'||!exactU64(snapshot.device_epoch)||snapshot.device_epoch==='0')throw Error('Invalid native close snapshot identity');
   const previous=model.state();if(previous.device_serial!==snapshot.device.serial||previous.device_epoch!==snapshot.device_epoch){nativeActivity=null;published=null;}
   model.bind(snapshot.device.serial,snapshot.device_epoch);
  }else if(snapshot.device_epoch!=='0')throw Error('Invalid disconnected close snapshot identity');
  daemonActivity=summary;daemonUncertaintyKnown ||= summary.uncertain_since_revision!==null;daemonObservationValid=true;
  if(!snapshot.connected)model.unavailable();else if(!daemonPending()&&!daemonUncertain()&&!unconfirmedControl)model.observe(snapshot);
  window.StartupRouting?.observe(snapshot);closing.captureAvailable=true;closing.knownDirty ||= knownDirty();render();await publish();return snapshot;
 }

 async function checkpoint(token){
  if(!currentClose(token))throw Error('Close cancelled');const snapshot=await prepareCloseSnapshot(token);if(!currentClose(token))throw Error('Close cancelled');
  if(snapshot===null)throw Error('Current session observation is unavailable. Keep the app open, or choose Close without saving.');
  const deadline=now()+2000;let attempts=0;
  while(model.state().pending_controls&&now()<deadline&&attempts++<20){await new Promise(resolve=>setTimeout(resolve,50));if(!currentClose(token))throw Error('Close cancelled');await prepareCloseSnapshot(token);}
  requireSettledDaemon();
  if(unconfirmedControl)throw Error('A failed control left device state unconfirmed. Reconnect before saving recovery, or choose Close without saving.');
  const captureId=closing.capture_id;if(typeof captureId!=='string'||!/^[0-9a-f]{32}$/.test(captureId))throw Error('A current native close capture is required before saving recovery');
  const value=model.checkpoint(model.state().name||'Last observed session',new Date(),{lastKnown:true});
  const requested=activity(),state=acceptActivity(await bounded(()=>window.acDevice.setSessionActivity(requested),'Session activity'),requested);published=JSON.stringify(requested);
  const before=await readLibrary(state.serial);if(!currentClose(token))throw Error('Close cancelled');
  const saved=await A.createClient(transport({request_id:token,activity:state,capture_id:captureId})).saveLast(before,value);
  if(!currentClose(token))throw Error('Close cancelled');adopt(saved,state.serial,libraryGeneration);closing.checkpoint=value;return value;
 }
 async function complete(token,discard=false){if(currentClose(token)){await bounded(()=>window.acDevice.completeSessionClose(token,discard),'Closing');retire(token);closing=null;window.__sessionExitPending=true;}}
 async function finish(token,discard=false){if(!currentClose(token))return;if(!discard)await checkpoint(token);await complete(token,discard);}
 async function afterCheckpoint(token){if(window.AppPreferences?.current().confirmExit===false)await complete(token);else showClose(token);}
 async function cancelClose(){
  const request=closing;if(!request||window.__sessionExitPending)return;
  try{await bounded(()=>window.acDevice.cancelSessionClose(request.request_id),'Cancelling close');}
  catch(error){await failClose(request.request_id,Error('Close could not be cancelled: '+String(error.message||error)));return;}
  if(!currentClose(request.request_id))return;retire(request.request_id);closing=null;window.acDevice.endSessionClose();window.closeModal();poll();
 }
 function showClose(token,error=null,saving=false){
  if(!currentClose(token))return;const value=closing.checkpoint;
  window.showModal({title:error?'Session could not be saved':'Save session before closing?',keepOpen:true,localOnly:true,body:'<p id="sessionCloseStatus"></p><label>Save as <select id="sessionCloseFormat"><option value="app">App session — all observed settings</option><option value="stock">Stock .as — compatible with Antelope</option></select></label><p><button class="mini" id="sessionCloseDiscard">Close without saving</button> <button class="mini" id="sessionCloseRetry">Try again</button></p>',primary:'Save session',onPrimary:()=>runClose(token,async()=>{
   if(saving)return;const saved=await checkpoint(token),stock=get('sessionCloseFormat')?.value==='stock';if(stock&&!saved.stock_document)throw Error(saved.observation.read_errors.stock_export);
   const document=stock?saved.stock_document:saved.observation,path=await window.acDevice.saveSessionDocument(W.serialize(document),saved.name);if(!path||!currentClose(token))return;await remember(document,path);await finish(token);
  })});
  get('sessionCloseStatus').textContent=error?String(error.message||error):saving?'Getting ready to close…':'This session has unsaved changes.';
  const primary=get('sessionCloseStatus').closest('[role="dialog"]')?.querySelector('.primary');if(primary)primary.disabled=saving;
  get('sessionCloseRetry').hidden=!error;get('sessionCloseRetry').onclick=()=>runClose(token,async()=>{await checkpoint(token);await afterCheckpoint(token);});
  // Closing without saving keeps the automatic recovery copy when one was written; after a failure there is none to keep.
  get('sessionCloseDiscard').disabled=!error&&!value;get('sessionCloseDiscard').onclick=()=>runClose(token,()=>finish(token,Boolean(error)));
 }
 async function failClose(token,error){
  if(!currentClose(token))return;
  try{await bounded(()=>window.acDevice.releaseSessionCloseSnapshot(token,closing.capture_id||null),'Releasing close preparation');}
  catch(releaseError){error=Error(String(error.message||error)+' Close preparation could not be released: '+String(releaseError.message||releaseError)+'. Keep the app open and retry; the close remains pending.');}
  if(currentClose(token))showClose(token,error);
 }
 async function runClose(token,action){if(!currentClose(token)||closing.operationPending)return;closing.operationPending=true;try{await action();}catch(error){await failClose(token,error);}finally{if(currentClose(token))closing.operationPending=false;}}
 async function requestClose(request){
  if(!request||typeof request.request_id!=='string'||!request.request_id)return;
  if(retiredRequests.has(request.request_id)||closing?.request_id===request.request_id||window.__sessionExitPending)return;
  try{if(!await bounded(()=>window.acDevice.isSessionCloseActive(request.request_id),'Close request'))return;}catch(error){message('Close request could not be checked: '+error.message);return;}
  if(retiredRequests.has(request.request_id)||closing?.request_id===request.request_id||window.__sessionExitPending)return;
  closing={...request,checkpoint:null,knownDirty:Boolean(request.activity?.dirty||knownDirty()),captureAvailable:false};window.acDevice.beginSessionClose();if(closing.knownDirty)showClose(request.request_id,null,true);
  try{await window.acDevice.waitSessionIdle();if(!currentClose(request.request_id))return;const snapshot=await prepareCloseSnapshot(request.request_id);if(!currentClose(request.request_id))return;
   if(snapshot===null||!snapshot.connected){if(!closing.knownDirty){await complete(request.request_id);return;}if(snapshot===null)throw Error('Current session observation is unavailable. Keep the app open, or choose Close without saving.');}
   if(activity().comparable&&model.state().dirty===false&&!nativeActivity?.dirty){await complete(request.request_id);return;}
   if(!get('sessionCloseStatus'))showClose(request.request_id,null,true);await checkpoint(request.request_id);await afterCheckpoint(request.request_id);
  }catch(error){await failClose(request.request_id,error);}
 }
 function interceptModalClose(){if(closing&&get('sessionCloseStatus')){cancelClose();return true;}return false;}
 function initialize(){
  if(initialized)return;initialized=true;const execute=action=>async()=>{try{await action();}catch(error){message(`Session failed: ${error.message||error}`);}};
  if(get('sessionOpen'))get('sessionOpen').onclick=execute(openFile);
  if(get('sessionSaveAs'))get('sessionSaveAs').onclick=execute(saveAs);
  if(get('sessionLast'))get('sessionLast').onclick=execute(lastSession);
  if(get('sessionRecentOpen'))get('sessionRecentOpen').onclick=execute(recentFile);
  const listen=window.__TAURI__?.event?.listen;
  if(window.acDevice?.isNative&&listen)listen('ac-session-close-request',event=>requestClose(event.payload)).then(async()=>{closeReady=true;await publish();window.__sessionActivityReady=daemonObservationValid;const request=await window.acDevice.pendingSessionClose();if(request)await requestClose(request);}).catch(error=>message('Session close recovery could not be initialized: '+error.message));
  render();poll();
 }
 window.SessionLifecycle={initialize,poll,refresh,select,fileSaved,fileOpened,openFile,saveAs,lastSession,recentFile,applied,requestClose,cancelClose,interceptModalClose,state:()=>({activity:{...model.state(),dirty:activity().dirty,unknown:!activity().comparable},daemon_activity:daemonActivity?copy(daemonActivity):null,daemon_uncertainty_retained:daemonUncertaintyKnown,comparable:activity().comparable,library:library?copy(library):null,closing:Boolean(closing)})};
 if(document.readyState==='loading')document.addEventListener('DOMContentLoaded',initialize,{once:true});else initialize();
})();
