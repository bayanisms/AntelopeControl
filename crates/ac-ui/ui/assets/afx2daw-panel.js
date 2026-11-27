(function(root,factory){if(typeof module==='object')module.exports=factory;else root.Afx2DawPanel=factory(root);})(typeof window==='object'?window:globalThis,function(root){
 'use strict';
 let busy=false,lastError='';
 const validId=s=>typeof s==='string'&&s.length<=96&&/^session-\d+-\d+-\d+$/.test(s);
 const validHash=s=>typeof s==='string'&&/^[0-9a-f]{64}$/.test(s);
 function view(s,ready=Boolean(root.__deviceControlReady)){
  const h=s.afx2daw_host,o=root.AfxOwnership?.view(s),known=Boolean(h&&o?.known);
  const active=Array.isArray(h?.channels)?h.channels.filter(c=>c.phase!=='retired').length:0;
  const unack=Array.isArray(h?.unacknowledged_allocations)?h.unacknowledged_allocations.length:0;
  const free=known&&!active&&!unack&&!o.clients&&!o.recovering;
  const idle=!busy&&!root.__sessionBusy;
  // Pinned Discrete4 / AFX2DAW1.2.1 requirement. A USB HID control handle
  // establishes neither the selected audio transport nor native plugin audio.
  const requirement='The AFX2DAW DAW plugin requires Thunderbolt and the Antelope audio driver. Onboard AFX on the inputs works over USB.';
  const driver=requirement+' '+({absent:'The driver is not detected.',detected:'The driver is detected; plugin audio is unverified.',error:'The driver check is unavailable.',not_probed:'Plugin audio is unverified.',unsupported_platform:'Native plugin audio is unavailable on this platform.'}[h?.audio_driver?.state]||'Plugin audio is unverified.');
  const text={stopped:'AFX2DAW is stopped.',starting:'Preparing AFX2DAW…',recovering:'Checking reconnected plugin channels…',running:h?.global_stock_endpoint_enabled?'AFX2DAW is listening for plugins.':'Private AFX2DAW test session is active.',parked:'AFX2DAW is waiting for its device.',faulted:'AFX2DAW needs recovery.'}[h?.phase]||'AFX2DAW status unavailable.';
  return {start:idle&&ready&&free&&['stopped','faulted'].includes(h?.phase),
   stop:idle&&free&&h?.global_stock_endpoint_enabled===true&&['running','parked'].includes(h.phase)&&!h.inflight&&!h.pending_jobs,
   recover:idle&&ready&&known&&['stopped','faulted'].includes(h?.phase),text,driver,active};
 }
 function eligible(row){return validId(row?.id)&&validHash(row?.source_sha256)&&row.closed===false&&row.hardware_io===false&&row.hardware_authority===false&&Array.isArray(row.channels)&&row.channels.length<=32&&Array.isArray(row.unacknowledged_allocations)&&row.unacknowledged_allocations.length===0;}
 async function act(action){
  if(busy)throw Error('AFX2DAW operation in progress');
  const v=view(root.state),allowed={start:v.start,stop:v.stop,resume:v.recover};
  if(!allowed[action?.action])throw Error('AFX2DAW state changed; reopen its controls');
  busy=true;lastError='';root.renderAfx?.();
  try{return await root.acDevice.afx2dawService(action);}catch(e){lastError=String(e);throw e;}
  finally{busy=false;root.renderAfx?.();}
 }
 async function resume(row,epoch){
  if(!eligible(row))throw Error('Saved AFX2DAW session needs channel review');
  if(!root.__deviceControlReady||root.state.read_hydration_epoch!==epoch)throw Error('Device changed; reopen saved AFX2DAW sessions');
  return act({action:'resume',id:row.id,source_sha256:row.source_sha256});
 }
 async function saved(){
  const epoch=root.state.read_hydration_epoch;
  if(busy)throw Error('AFX2DAW operation in progress');
  let rows;busy=true;lastError='';root.renderAfx?.();
  try{rows=await root.acDevice.listAfx2dawSessions();}catch(e){lastError=String(e);throw e;}
  finally{busy=false;root.renderAfx?.();}
  if(!Array.isArray(rows)||rows.length>16)throw Error('Saved AFX2DAW session list is invalid');
  const choices=rows.filter(eligible);
  if(!choices.length){root.showModal({title:'Saved AFX2DAW sessions',body:rows.length?'Saved channels need manual review before they can be recovered.':'No interrupted AFX2DAW sessions were found.',primary:'Close'});return;}
  const review=rows.length-choices.length;
  root.showModal({title:'Recover AFX2DAW session',body:`<p>The saved channels will be compared with the connected device before they are resumed. Conflicting hardware stays unchanged.</p>${review?`<p>${review} other saved session(s) need manual review.</p>`:''}<select id="afx2daw-saved-choice" class="mini" aria-label="Saved AFX2DAW session"></select>`,primary:'Resume',onPrimary:async()=>{
   const id=root.document.getElementById('afx2daw-saved-choice')?.value;const row=choices.find(r=>r.id===id);return resume(row,epoch).catch(error=>root.log?.(`AFX2DAW: ${error}`));
  }});
  const select=root.document.getElementById('afx2daw-saved-choice');
  if(select)for(const row of choices){const option=root.document.createElement('option');option.value=row.id;option.textContent=`${row.channels.filter(c=>!c.retired).length} saved channel(s) · ${row.id}`;select.appendChild(option);}
 }
 function render(s,grid){
  if(!root.acDevice?.isNative)return;
  const v=view(s),doc=root.document,box=doc.createElement('div');box.className='toolbar';box.style.gridColumn='1/-1';
  const status=doc.createElement('span');status.textContent=`${v.text}${v.driver?' '+v.driver:''}${lastError?' '+lastError:''}`;box.appendChild(status);
  for(const [label,enabled,run] of [['Start AFX2DAW',v.start,()=>act({action:'start'})],['Stop AFX2DAW',v.stop,()=>act({action:'stop'})],['Saved sessions',v.recover,saved]]){
   const b=doc.createElement('button');b.className='mini';b.textContent=label;b.disabled=!enabled;b.onclick=()=>run().catch(e=>root.log?.(`AFX2DAW: ${e}`));box.appendChild(b);
  }
  grid.appendChild(box);
 }
 return Object.freeze({view,eligible,resume,act,saved,render,get busy(){return busy;}});
});
