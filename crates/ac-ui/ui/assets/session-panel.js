/* Local scenes, stock JSON compatibility and explicit reviewed recall. */
(function(){
 'use strict';
 const D=window.SessionDocument,W=window.SessionWorkflows||D;
 let saved=null,plan=null,busy=false,cancelled=false,slots=Array(8).fill(null),storageKey=null,undo=null,afxUndo=null,afxLinkUndo=null;
 let storageDocument=null,storageRead=null,storageChecked=0,storageError=null,storageGeneration=0,afxChooserGeneration=0,selectedSlot=-1;
 const sceneStore=window.LocalScenes.create({load:serial=>window.acDevice.loadLocalScenes(serial),edit:(serial,changes)=>window.acDevice.editLocalScenes(serial,changes),migrate:(serial,legacy)=>window.acDevice.migrateLocalScenes(serial,legacy)},()=>window.localStorage);
 const el=id=>document.getElementById(id),text=(id,value)=>{if(el(id))el(id).textContent=value;};
 // The operation bar is for work in flight and failures; finished results stay in the session panel.
 const failed=value=>/^Session failed|^[^:]* stopped: /.test(String(value));
 function message(value){text('sessionStatus',value);const bar=el('sessionOperationBar');if(!bar)return;
  if(failed(value)){bar.hidden=false;text('sessionOperationText',value);}else if(busy&&!bar.hidden)text('sessionOperationText',value);else bar.hidden=true;}
 function selection(){return [...(el('sessionCategories')?.querySelectorAll?.('input:checked')||[])].map(v=>v.value);}
 function showProgress(value){
  const note=`${value.phase} · ${value.completed||0}/${value.total||0} ${value.phase==='capturing'?'configurations':'steps'}${value.error?' · '+value.error:''}`;
  message(note);text('sessionOperationText',note);if(el('sessionOperationBar'))el('sessionOperationBar').hidden=false;
 }
 function storeKey(){return window.__deviceSerial||'unknown';}
 function storageIdentity(){
  const key=storeKey();if(key!==storageKey){storageGeneration++;storageKey=key;storageDocument=null;storageRead=null;storageChecked=0;storageError=null;slots=Array(8).fill(null);undo=null;afxUndo=null;afxLinkUndo=null;}
  return key;
 }
 function adoptStorage(data,key,generation){
  if(key!==storeKey()||generation!==storageGeneration)throw Error('Device changed while reading or saving local scenes');
  const doc=window.LocalScenes.validate(data,key);
  if(storageDocument&&BigInt(doc.revision)<BigInt(storageDocument.revision))return W.clone(storageDocument);
  storageDocument=doc;slots=doc.slots;undo=doc.undo;afxUndo=doc.afxUndo;afxLinkUndo=doc.afxLinkUndo;storageError=null;return W.clone(doc);
 }
 async function readStorage(){
  const key=storageIdentity(),generation=storageGeneration;if(storageRead)return storageRead;
  storageChecked=Date.now();const pending=(async()=>{try{return adoptStorage(await sceneStore.read(key),key,generation);}catch(error){if(key===storeKey()&&generation===storageGeneration)storageError=error;throw error;}finally{if(storageRead===pending)storageRead=null;}})();
  storageRead=pending;return pending;
 }
 async function persist(nextSlots=slots,nextUndo=undo,nextAfx=afxUndo,nextAfxLink=afxLinkUndo,before=storageDocument,requiredFields=[]){
  if(!before||before.device_serial!==storeKey())throw Error('Read local scenes for the current device before saving');
  const generation=storageGeneration,previous=W.clone(before),next={...previous,slots:W.clone(nextSlots),undo:W.clone(nextUndo),afxUndo:W.clone(nextAfx),afxLinkUndo:W.clone(nextAfxLink)};
  const result=adoptStorage(await sceneStore.save(previous,next,requiredFields),previous.device_serial,generation);
  if(window.LocalScenes.changes(next,result).some(change=>requiredFields.includes(change.field)))throw Error('The saved recovery changed in another window; review before applying settings');
  return result;
 }
 async function refreshScenes(){try{await readStorage();}finally{drawScenes();}}
 async function readRecovery(categories){await readStorage();return undo&&W.canonical([...undo.categories].sort())===W.canonical([...categories].sort())?W.clone(undo.document):null;}
 function summary(resetName=false){
  const native=Boolean(window.acDevice?.isNative),localOnly=selection().length===1&&selection()[0]==='labels',ready=native&&(localOnly?Boolean(window.__deviceSerial&&window.state?.device_epoch&&window.state.device_epoch!=='0'):window.__deviceControlReady===true);
  if(el('sessionCapture'))el('sessionCapture').disabled=busy||!native;
  if(el('sessionDefaults'))el('sessionDefaults').disabled=busy;
  for(const id of ['sessionExport','sessionExportStock'])if(el(id))el(id).disabled=busy||!saved;
  if(el('sessionCompare'))el('sessionCompare').disabled=busy||!saved||!native;
  if(el('sessionPreview'))el('sessionPreview').disabled=busy||!saved||!ready;
  if(el('sessionApply'))el('sessionApply').disabled=busy||!plan?.operations.length||!ready;
  if(el('sessionCancel'))el('sessionCancel').disabled=!busy;
  if(el('sessionImport'))el('sessionImport').disabled=busy;
  for(const input of el('sessionCategories')?.querySelectorAll?.('input')||[])input.disabled=busy;
  if(el('sessionUndo'))el('sessionUndo').disabled=busy||!undo||!storageDocument||Boolean(storageError)||!native;
  if(el('sessionOperationCancel'))el('sessionOperationCancel').disabled=!busy;
  if(!busy&&el('sessionOperationBar')&&!failed(el('sessionOperationText')?.textContent||''))el('sessionOperationBar').hidden=true;
  if(saved){
   if(resetName&&el('sessionName'))el('sessionName').value=saved.name||'Stock Discrete4 session';
   const stock=Boolean(saved.session_components);
   text('sessionDetails',stock?`STOCK JSON SESSION · Discrete4 · ${Object.keys(saved.session_components).length} components. Import only reads this file; Preview recall shows the supported changes.`:
    `${saved.source.fixture_origin||saved.source.transport_mode==='fake_transport'?'OFFLINE FIXTURE':'SAVED OBSERVATION'} · ${saved.source.device.serial} · ${new Date(saved.saved_at).toLocaleString()} · ${Object.keys(saved.observed).length} domains · ${Object.keys(saved.read_errors).length} read errors. Imported values never replace live state.`);
   text('sessionData',W.serialize(saved));
  }
 }
 function clearComparison(){el('sessionChanges')?.replaceChildren();}
 function load(doc){saved=W.validate(doc);selectedSlot=-1;plan=null;clearComparison();summary(true);window.SessionLifecycle?.select(saved);}
 async function run(action){try{await action();}catch(error){message(`Session failed: ${error.message||error}`);}}
 async function exclusive(action){if(busy)throw Error('Session operation already running');busy=true;cancelled=false;summary();try{return await action();}finally{busy=false;summary();renderScenes();}}
 async function current(name){return D.capture(await window.acDevice.sessionSnapshot(),name);}
 async function capture(name){return window.__deviceControlReady===true&&window.acDevice.captureSession?window.acDevice.captureSession(name,{onProgress:showProgress,cancelled:()=>cancelled}):current(name);}
 async function exportText(doc,name){
  const serialized=W.serialize(doc);
  if(window.acDevice?.isNative)return window.acDevice.exportSession(serialized,name);
  const url=URL.createObjectURL(new Blob([serialized],{type:'application/json'}));
  try{const link=documentElement('a');link.href=url;link.download=(name.replace(/[^a-z0-9_-]/gi,'_').slice(0,80)||'setup')+(doc.session_components?'.as':'.ac-session.json');document.body.appendChild(link);link.click();link.remove();}finally{setTimeout(()=>URL.revokeObjectURL(url),1000);}
  return 'JSON download';
 }
 function documentElement(tag){return document.createElement(tag);}
 function showPlan(value){
  plan=value;clearComparison();
  for(const op of value.operations){
   const rows=op.rack_plan?[...op.rack_plan.changed.map(strip=>({label:`AFX strip ${strip}`,before:op.rack_plan.originals[strip].effects,expected:op.rack_plan.desired[strip].effects})),...op.rack_plan.pairs.filter(pair=>op.rack_plan.before.links[pair]!==op.rack_plan.finalLinks[pair]).map(pair=>({label:`AFX pair ${pair}`,before:op.rack_plan.before.links[pair]?'Linked':'Independent',expected:op.rack_plan.finalLinks[pair]?'Linked':'Independent'}))]:[op];
   for(const item of rows){const row=documentElement('tr');for(const text of [item.label,'Will apply',JSON.stringify(item.expected).slice(0,512),JSON.stringify(item.before).slice(0,512)]){const cell=documentElement('td');cell.textContent=text;row.appendChild(cell);}el('sessionChanges').appendChild(row);}
  }
  message(`${value.operations.length} changes prepared for ${value.device.serial}. ${value.warnings.join(' · ')}${value.categories.some(c=>['clock','phantom'].includes(c))?' Clock / phantom categories are selected.':''} Device changes use confirmed hardware readback; channel names are saved locally. Cancel stops before the next step.`);summary();
 }
 function renderScenes(){
  window.SessionLifecycle?.poll();
  window.RoutingNames?.poll();window.StartupRouting?.render();
  storageIdentity();drawScenes();
  if(window.acDevice?.isNative&&storageKey!=='unknown'&&!storageRead&&Date.now()-storageChecked>=2000)refreshScenes().catch(error=>message('Local scenes unavailable: '+error.message));
 }
 function drawScenes(){
  storageIdentity();summary();const wrap=el('scenesWrap');if(!wrap)return;
  wrap.dataset??={};const key=JSON.stringify([storageKey,storageDocument?.revision,Boolean(storageError),Boolean(window.acDevice?.isNative),busy,selectedSlot]);if(wrap.dataset.localKey===key)return;wrap.dataset.localKey=key;wrap.replaceChildren();const cardDevice=storageKey;
  slots.forEach((slot,index)=>{
   const card=documentElement('div');card.className='scene-card';card.dataset.state=!slot?'empty':index===selectedSlot?'loaded':'stored';card.title=`Local scene ${index+1}`;
   const lamp=documentElement('i');lamp.className='scene-lamp';card.appendChild(lamp);
   for(const [cls,value]of [['scene-num',String(index+1).padStart(2,'0')],['scene-name',slot?.name||'Empty scene'],['scene-meta',slot?new Date(slot.saved_at).toLocaleString():'Empty']]){const item=documentElement('div');item.className=cls;item.textContent=value;card.appendChild(item);}
   const use=documentElement('button');use.className='mini';use.dataset.localOnly='';use.dataset.sceneAction='load';use.textContent='Load';use.title='Pick this scene for recall below';use.disabled=busy||!slot||Boolean(storageError);use.onclick=()=>run(async()=>{if(cardDevice!==storeKey())throw Error('Device changed; select a current scene');await readStorage();if(!slots[index])throw Error('This local scene is now empty');const doc=slots[index].document;selectedSlot=index;await reviewRecall(doc,`Scene ${index+1}`);selectedSlot=index;drawScenes();});card.appendChild(use);
   const save=documentElement('button');save.className='mini';save.dataset.localOnly='';save.dataset.sceneAction='save';save.textContent='Save';save.title='Store the current device setup in this slot';save.disabled=busy||!window.acDevice?.isNative||!storageDocument||Boolean(storageError);save.onclick=()=>run(()=>exclusive(async()=>{if(cardDevice!==storeKey())throw Error('Device changed; select a current scene');const before=await readStorage();const doc=await capture(el('sessionName').value||`Scene ${index+1}`);if(before.device_serial!==storeKey()||doc.source.device.serial!==before.device_serial)throw Error('Device changed during scene capture');const next=before.slots.slice();next[index]={name:doc.name,saved_at:new Date().toISOString(),document:doc};await persist(next,before.undo,before.afxUndo,before.afxLinkUndo,before,[`slot:${index}`]);load(doc);selectedSlot=index;drawScenes();message(`Scene ${index+1} saved on this computer.`);}));card.appendChild(save);
   const remove=documentElement('button');remove.className='mini';remove.dataset.localOnly='';remove.dataset.sceneAction='delete';remove.textContent='Delete';remove.title='Remove this saved scene from this computer';remove.disabled=busy||!slot||!storageDocument||Boolean(storageError);remove.onclick=()=>{const name=slot?.name||`Scene ${index+1}`;window.showModal({title:`Delete scene ${index+1}`,localOnly:true,body:'<p id="sceneDeleteNote"></p>',primary:'Delete scene',onPrimary:()=>run(()=>exclusive(async()=>{if(cardDevice!==storeKey())throw Error('Device changed; select a current scene');const before=await readStorage();if(!before.slots[index])throw Error('This local scene is already empty');const next=before.slots.slice();next[index]=null;await persist(next,before.undo,before.afxUndo,before.afxLinkUndo,before,[`slot:${index}`]);if(selectedSlot===index)selectedSlot=-1;drawScenes();message(`Scene ${index+1} deleted from this computer. Device settings were not changed.`);}))});text('sceneDeleteNote',`Delete "${name}" from this computer? This cannot be undone. Device settings are not changed.`);};card.appendChild(remove);wrap.appendChild(card);
  });
 }
 async function previewAfx(document,strip){
  return exclusive(async()=>{
   showProgress({phase:'Reading current AFX chain'});const candidate=await window.acDevice.prepareAfxPreset(document,strip);
   const title=documentElement('div');title.textContent=`Strip ${strip} · ${candidate.effects.map(e=>window.SessionCatalog.effects.find(v=>v.type_id===e.type_id)?.display_name||e.name).join(' → ')||'Empty chain'} · ${candidate.steps.length} rack edits; each parameter and bypass write is verified. ${candidate.paired?'This is a linked pair.':''}`;
   window.showModal({title:'Apply AFX chain preset',body:'<div id="afxPresetReview"></div>',primary:'Apply preset',onPrimary:()=>run(()=>exclusive(async()=>{
    await window.acDevice.applyAfxPreset(candidate,{cancelled:()=>cancelled,onProgress:showProgress,onBackup:async document=>{if(candidate.device.serial!==storeKey())throw Error('Device changed before saving AFX recovery');await readStorage();if(candidate.device.serial!==storeKey())throw Error('Device changed before saving AFX recovery');await persist(slots,undo,{strip,document},afxLinkUndo,storageDocument,['afxUndo']);}});
    message('AFX preset applied and verified. Previous chain saved for recovery.');
   }))});el('afxPresetReview').appendChild(title);return candidate;
  });
 }
 function canRecoverAfxPair(pair){storageIdentity();return !storageError&&afxLinkUndo?.pair===pair;}
 function openAfxPairRecovery(pair){return run(async()=>{
  await readStorage();if(afxLinkUndo?.pair!==pair)return;const backup=W.clone(afxLinkUndo);
  window.showModal({title:'Restore previous AFX pair',body:'<p id="afxPairRecoveryReview"></p><p>Both chains and their stereo-link state will be restored using verified controls.</p>',primary:'Restore pair',onPrimary:()=>run(()=>exclusive(async()=>{await window.acDevice.recoverAfxLink(backup,{cancelled:()=>cancelled,onProgress:showProgress});message('Previous AFX pair restored and verified.');}))});
  text('afxPairRecoveryReview',`AFX strips ${pair*2} and ${pair*2+1} · ${backup.linked?'linked':'independent'}`);
 });}
 async function openAfxLink(pair,linked){
  return run(()=>exclusive(async()=>{
   showProgress({phase:'Reading AFX pair'});const candidate=await window.acDevice.prepareAfxLink(pair,linked);await readStorage();
   const recovery=afxLinkUndo?.pair===pair?afxLinkUndo:null;
   window.showModal({title:linked?'Link AFX stereo pair':'Unlink AFX stereo pair',body:`<p id="afxLinkReview"></p><p>${linked?'The right chain will receive the left chain’s processors, parameters and bypass states. Subsequent edits affect both channels.':'Both chains keep their current processors and settings. Subsequent edits are independent.'}</p><p>The current pair is saved before the first change.</p><button class="mini" id="afxPairRecover" ${recovery?'':'disabled'}>Restore previous pair</button>`,primary:linked?'Copy left and link':'Unlink pair',onPrimary:()=>run(()=>exclusive(async()=>{
    await window.acDevice.applyAfxLink(candidate,{cancelled:()=>cancelled,onProgress:showProgress,onBackup:async backup=>{await readStorage();await persist(slots,undo,afxUndo,backup,storageDocument,['afxLinkUndo']);}});message('AFX stereo link verified. Previous chains saved for recovery.');
   }))});
   text('afxLinkReview',`AFX strips ${pair*2} and ${pair*2+1} · ${candidate.total} checked steps${candidate.clone?` · ${candidate.clone.steps.length} rack edits`:''}`);
   if(recovery)el('afxPairRecover').onclick=()=>run(()=>exclusive(async()=>{await window.acDevice.recoverAfxLink(recovery,{cancelled:()=>cancelled,onProgress:showProgress});message('Previous AFX pair restored and verified.');}));
  }));
 }
 function openAfxPreset(strip){return run(async()=>{
  const chooser=++afxChooserGeneration;await readStorage();if(chooser!==afxChooserGeneration)return;
  const serial=storeKey(),generation=storageGeneration,presets=window.AfxPresets.factory();let selected=presets.find(p=>p.available)?.document||{VERSION:'1.1.0',effects:[],linked:null};
  const checkDevice=()=>{if(serial!==storeKey()||generation!==storageGeneration||chooser!==afxChooserGeneration)throw Error('Device or preset chooser changed; reopen the AFX preset chooser');};
  window.showModal({title:`AFX strip ${strip} · presets`,body:'<label>Factory preset <select id="afxFactoryPreset"></select></label><p id="afxPresetInfo"></p><label>Import stock .afx JSON <input id="afxPresetImport" type="file" accept=".afx,application/json"></label><p><button id="afxPresetExport" class="mini">Save current chain as .afx</button> <button id="afxPresetRecover" class="mini">Use previous chain</button></p>',primary:'Preview preset',onPrimary:()=>run(()=>{checkDevice();return previewAfx(selected,strip);})});
  const info=el('afxPresetInfo'),picker=el('afxFactoryPreset');presets.forEach((p,i)=>{const option=documentElement('option');option.value=i;option.textContent=p.name+(p.available?'':' · '+p.reason);option.disabled=!p.available;picker.appendChild(option);});picker.value=String(presets.findIndex(p=>p.available));
  const checkChooser=()=>{checkDevice();if(el('afxPresetInfo')!==info)throw Error('Preset chooser changed; reopen it before selecting a preset');};
  const note=()=>{checkChooser();text('afxPresetInfo',window.AfxPresets.decode(selected).map(e=>window.SessionCatalog.effects.find(v=>v.type_id===e.type_id).display_name).join(' → '));};note();picker.onchange=()=>run(async()=>{checkChooser();selected=presets[Number(picker.value)].document;note();});
  el('afxPresetImport').onchange=event=>run(async()=>{const file=event.target.files?.[0];if(!file)return;if(file.size>65536)throw Error('AFX preset exceeds 64 KiB');const content=await file.text();checkChooser();selected=window.AfxPresets.parse(content);note();});
  el('afxPresetExport').onclick=()=>run(()=>exclusive(async()=>{checkDevice();const document=await window.acDevice.captureAfxPreset(strip);checkDevice();const path=await window.acDevice.exportSession(JSON.stringify(document,null,2)+'\n',`AFX-strip-${strip}`);message(`AFX chain saved to ${path}`);}));
  el('afxPresetRecover').disabled=!afxUndo||afxUndo.strip!==strip;el('afxPresetRecover').onclick=()=>run(async()=>{checkDevice();await readStorage();checkDevice();if(el('afxPresetInfo')!==info)throw Error('Preset chooser changed; reopen it before selecting recovery');if(!afxUndo||afxUndo.strip!==strip)throw Error('No previous chain is saved for this AFX strip');selected=W.clone(afxUndo.document);note();});
 });}
 async function openStereoLink(family,record,linked){
  return run(()=>exclusive(async()=>{
   const candidate=await window.acDevice.prepareStereoLink(family,record,linked),pre=family==='preamps',from=candidate.source+1,to=candidate.destination+1;
   const label=pre?`Inputs ${from}–${to}`:`Mixer ${Math.floor(record/16)+1} · inputs ${from}–${to}`;
   let note=linked?`Copy input ${from} to input ${to}, then keep their linked controls together.`:'Unlink the pair. Both inputs keep their current settings and become independent.';
   if(pre&&linked){const row=candidate.expected.preamps[candidate.destination],mic=candidate.expected.mic[candidate.destination],model=window.MicControls?.model(mic.target,mic.emu_model),name=mic.target?`${window.MicControls?.families.find(f=>f.target===mic.target)?.name||'Unknown'} · ${model?.name||'Unknown model'}`:'Off';note+=`\n${['Mic','Line','Instrument'][row.type]} · ${candidate.expected.gains[candidate.destination]} dB · ${row.phase_inv?'inverted':'normal'} polarity · 48V ${row.phantom?'ON':'off'} on input ${to} · mic emulation ${name}.`;}
   if(!pre&&linked){const row=candidate.expected.mixers[Math.floor(record/16)][candidate.destination];note+=`\nLevel ${window.MixerControls?.levelLabel(row.level)||row.level+' dB attenuation'}, mute ${row.mute?'on':'off'}, solo ${row.solo?'on':'off'}. Each input keeps its own pan.`;}
   window.showModal({title:`${linked?'Link':'Unlink'} ${label}`,body:'<pre id="stereoLinkReview" style="white-space:pre-wrap"></pre><p>The current setup is saved in Undo before changes. Cancel stops before the next control.</p>',primary:linked?'Copy left and link':'Unlink pair',onPrimary:()=>run(()=>exclusive(async()=>{
    await window.acDevice.applyStereoLink(candidate,{cancelled:()=>cancelled,onProgress:showProgress,onBackup:async document=>{await readStorage();await persist(slots,{document,categories:window.StereoLinks.categories(family)},afxUndo,afxLinkUndo,storageDocument,['undo']);}});message(`${label} ${linked?'linked':'unlinked'} and verified. Previous settings are available in Undo.`);
   }))});text('stereoLinkReview',note);
  }));
 }
 function initialize(){
  if(!el('sessionCapture'))return;
  el('sessionCapture').onclick=()=>run(()=>exclusive(async()=>{const captured=await capture(el('sessionName').value||'Scene 1');load(captured);message('State captured locally. Export JSON to keep a copy.');}));
  el('sessionExport').onclick=()=>run(async()=>{if(!saved)throw Error('Capture or import a session first');const renamed=saved.format?{...saved,name:el('sessionName').value.trim()}:saved;const path=await exportText(renamed,el('sessionName').value.trim()||'Stock setup');saved=renamed;summary();const activity=window.acDevice?.isNative?await window.SessionLifecycle?.fileSaved(renamed,path):null;message(`Session saved to ${path}. No settings were applied.${activity?.warning?' '+activity.warning:''}`);});
  el('sessionImport').onchange=event=>run(async()=>{const input=event.target;try{const file=input.files?.[0];if(!file)return;if(file.size>D.MAX_BYTES)throw Error('Session exceeds 256 KiB');load(W.parse(await file.text()));message('Session imported for inspection. No settings were applied.');}finally{input.value='';}});
  el('sessionCompare').onclick=()=>run(async()=>{
   if(!saved)throw Error('Capture or import a session first');if(saved.session_components){showPlan(await window.acDevice.prepareSession(saved,selection()));return;}
   const live=await current('Current device observation'),comparison=D.compare(saved,live);clearComparison();
   for(const change of comparison.changes){const row=documentElement('tr');for(const value of [change.path,change.kind,change.before,change.after]){const cell=documentElement('td');cell.textContent=value;row.appendChild(cell);}el('sessionChanges').appendChild(row);}
   message(`${comparison.same_device?'Same device':'Different device identity — comparison only'} · ${comparison.compared_domains.length} shared domains · ${comparison.total_changes} differences${comparison.truncated?' (first 200 shown)':''} · unavailable in one observation: ${comparison.unavailable_domains.join(', ')||'none'}. ${comparison.saved_is_fixture||comparison.current_is_fixture?'Includes offline fixture data. ':''}Cached readback only; use Refresh state for a new bounded device read.`);
  });
  if(el('sessionCategories'))for(const [key,label]of Object.entries(W.CATEGORIES||{})){const wrap=documentElement('label'),input=documentElement('input');input.type='checkbox';input.value=key;input.checked=W.DEFAULTS.includes(key);input.onchange=()=>{plan=null;summary();};wrap.appendChild(input);const caption=documentElement('span');caption.textContent=label;wrap.appendChild(caption);el('sessionCategories').appendChild(wrap);}
  if(el('sessionPreview'))el('sessionPreview').onclick=()=>run(()=>exclusive(async()=>{showProgress({phase:'Reading current setup'});showPlan(await window.acDevice.prepareSession(saved,selection()));}));
  if(el('sessionApply'))el('sessionApply').onclick=()=>run(()=>exclusive(async()=>{if(!plan)throw Error('Preview a recall first');const active=plan;plan=null;await window.acDevice.recallSession(active,{cancelled:()=>cancelled,onProgress:showProgress,onBackup:async document=>{await readStorage();await persist(slots,{document,categories:active.categories},afxUndo,afxLinkUndo,storageDocument,['undo']);}});const warning=await window.SessionLifecycle?.applied(el('sessionName')?.value);message('Selected session settings applied and verified. The previous setup is available in Undo last recall.'+(warning?' '+warning:''));}));
  for(const id of ['sessionCancel','sessionOperationCancel'])if(el(id))el(id).onclick=()=>{cancelled=true;message('Cancellation requested; an in-flight control finishes its bounded readback.');};
  if(el('sessionUndo'))el('sessionUndo').onclick=()=>run(async()=>{await readStorage();if(!undo)throw Error('No previous recall');load(undo.document);for(const input of el('sessionCategories').querySelectorAll('input'))input.checked=undo.categories.includes(input.value);message('Previous setup selected for recovery. Preview recall to review the changes.');});
  if(el('sessionDefaults'))el('sessionDefaults').onclick=()=>run(()=>reviewRecall(W.clone(window.SessionCatalog.stock_default),'Factory defaults'));
  if(el('sessionExportStock'))el('sessionExportStock').onclick=()=>run(async()=>{const result=saved.session_components?{document:saved,warnings:[]}:W.toStock(saved);const path=await exportText(result.document,el('sessionName').value||'Discrete4 setup');const activity=window.acDevice?.isNative?await window.SessionLifecycle?.fileSaved(result.document,path):null;message(`Stock JSON session saved to ${path}. ${result.warnings.join(' · ')}${activity?.warning?' · '+activity.warning:''}`);});
  renderScenes();summary();
 }
 function selectCategories(keys){for(const input of el('sessionCategories')?.querySelectorAll?.('input')||[])input.checked=keys.includes(input.value);}
async function reviewRecall(document,label){load(document);selectCategories(W.DEFAULTS);window.showTab?.('scenes');message(`${label} selected. Reading the current setup to compare…`);await exclusive(async()=>{showProgress({phase:'Reading current setup'});showPlan(await window.acDevice.prepareSession(document,selection()));});}
async function reviewRouting(document){load(document);for(const input of el('sessionCategories')?.querySelectorAll?.('input')||[])input.checked=input.value==='routing';window.showTab?.('scenes');await exclusive(async()=>showPlan(await window.acDevice.prepareSession(document,['routing'])));}
 window.SessionPanel={reviewRouting,deviceSettingsOperation:action=>exclusive(async()=>{try{return await action({cancelled:()=>cancelled,onProgress:showProgress});}catch(error){message('Device settings stopped: '+(error.message||error)+'. Review saved recovery.');throw error;}}),saveDeviceSettingsUndo:async document=>{D.validate(document);await readStorage();await persist(slots,{document,categories:['clock','settings']},afxUndo,afxLinkUndo,storageDocument,['undo']);summary();},reviewDeviceSettingsRecovery:document=>{load(document);for(const input of el('sessionCategories')?.querySelectorAll?.('input')||[])input.checked=['clock','settings'].includes(input.value);window.closeModal();window.showTab?.('scenes');},reverbOperation:action=>exclusive(async()=>{try{return await action({cancelled:()=>cancelled,onProgress:showProgress});}catch(error){message('Auraverb stopped: '+(error.message||error)+'. Review the saved reverb setup for recovery.');throw error;}}),saveReverbUndo:async document=>{D.validate(document);await readStorage();await persist(slots,{document,categories:['reverb']},afxUndo,afxLinkUndo,storageDocument,['undo']);summary();},reviewReverbRecovery:document=>{load(document);for(const input of el('sessionCategories')?.querySelectorAll?.('input')||[])input.checked=input.value==='reverb';window.closeModal();window.showTab?.('scenes');},inputOperation:action=>exclusive(async()=>{try{return await action({cancelled:()=>cancelled,onProgress:showProgress});}catch(error){message('Mic configuration stopped: '+(error.message||error)+'. Review the saved input setup for recovery.');throw error;}}),saveInputUndo:async document=>{D.validate(document);await readStorage();await persist(slots,{document,categories:['inputs','phantom','mic','links']},afxUndo,afxLinkUndo,storageDocument,['undo']);summary();},renderScenes,refreshScenes,readRecovery,openStereoLink,openAfxPreset,openAfxLink,canRecoverAfxPair,openAfxPairRecovery,cancel:()=>{cancelled=true;},load,previewAfx};
 if(document.readyState==='loading')document.addEventListener('DOMContentLoaded',initialize,{once:true});else initialize();
})();
