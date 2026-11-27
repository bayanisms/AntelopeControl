/* Stock Auraverb editing, factory/import/export and explicit recovery. */
(function(){
 'use strict';const R=window.ReverbControls,S=window.SessionWorkflows,D=window.SessionDocument,el=id=>document.getElementById(id),esc=v=>String(v).replace(/[&<>"']/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));let generation=0;
 const names={color:'Color',predelay:'Pre-delay',early_ref_gain:'Early reflections',late_ref_delay:'Late reflections delay',richness:'Richness',reverb_time:'Reverb time',room_size:'Room size',reverb_level:'Output level'},returnNames=['Monitor / Headphone 1','Headphone 2','Headphone 3','Headphone 4'];
 // Stock ReverbPot sweep and the knob centres on the 1816px-wide Auraverb faceplate.
 const angle=(c,v)=>-135+270*(Number(v)-c.minimum)/(c.maximum-c.minimum),potLeft=i=>((189+206*i)/18.16).toFixed(2);
 async function open(focus=null){
  const token=++generation;let snapshot=await window.acDevice.sessionSnapshot();
  if(token!==generation)return;const r=snapshot.read_hydration;
  if(!snapshot.connected||r?.device_epoch!==snapshot.device_epoch||r.fixture_origin||!r.reverb_config||r.reverb_returns?.length!==4||r.reverb_sends?.length!==33)throw Error('Current Auraverb state unavailable');
  const editable=snapshot.writes_enabled&&snapshot.transport_mode==='device_control'&&r.progress?.phase==='ready',serial=snapshot.device.serial,key='ac-reverb-recovery-v1-'+serial;
  let draft={config:{},sends:{},returns:{}},plan=null,busy=false,status,recovery=null,recoveryError=null,frame=0,dragging=false;
  async function readRecovery(){
   const durable=await window.SessionPanel.readRecovery?.(['reverb']);
   if(durable){D.validate(durable);if(durable.source.device.serial!==serial)throw Error('Reverb recovery belongs to a different interface');return durable;}
   let raw;try{raw=window.localStorage?.getItem(key);}catch(_){return null;}
   if(!raw)return null;const saved=D.parse(raw);if(saved.source.device.serial!==serial)throw Error('Reverb recovery belongs to a different interface');return saved;
  }
  try{recovery=await readRecovery();}catch(error){recoveryError=String(error.message||error);}
  if(generation!==token)return;
  const reset=()=>{draft.config=Object.fromEntries(R.fields.map(k=>[k,snapshot.read_hydration.reverb_config[k]]));draft.config.on=[0,1].includes(snapshot.read_hydration.reverb_config.on)?Boolean(snapshot.read_hydration.reverb_config.on):snapshot.read_hydration.reverb_config.on;draft.sends=Object.fromEntries(Array.from({length:16},(_,i)=>[i+1,{level:snapshot.read_hydration.reverb_sends[i+1].level,pan:snapshot.read_hydration.reverb_sends[i+1].pan}]));draft.returns=Object.fromEntries(snapshot.read_hydration.reverb_returns.map((v,i)=>[i,{level:v.level,mute:v.mute}]));};reset();
  function preview(){
   try{plan=editable?R.prepare(snapshot,draft):null;const ops=plan?.session.operations||[];el('reverbReview').textContent=editable?(ops.length?ops.map(op=>op.label).join('\n'):'No changes'):'Live state · editing requires writes enabled';el('reverbApply').disabled=!editable||busy||!ops.length;status.textContent='';}
   catch(error){plan=null;el('reverbApply').disabled=true;el('reverbReview').textContent='';status.textContent=String(error.message||error);}
   el('reverbPreset').value=R.match(draft.config);el('reverbRoom').textContent='Room shape: '+(R.catalog.displays.room.find(v=>v.raw===draft.config.room_size)?.text||'Unavailable');
   const face=el('reverbFace');if(face)face.className='verb-face'+(draft.config.on===true?'':' is-off');
  }
  // A dial drag previews once a frame, not on every value it passes through.
  function previewSoon(){frame||=requestAnimationFrame(()=>{frame=0;if(generation===token)preview();});}
  function spin(c,value=draft.config[c.field]){const p=el('verb-ptr-'+c.field);if(p?.style)p.style.transform=`rotate(${angle(c,value)}deg)`;}
  function nudge(c,value){const input=el('verb-'+c.field),exact=Math.min(c.maximum,Math.max(c.minimum,value)),v=Math.round(exact);if(!input.disabled&&v!==Number(input.value)){input.value=String(v);input.oninput();}return exact;}
  function render(){
   for(const id of ['reverbPreset','reverbImport','reverbExport','reverbFile'])el(id).disabled=false;el('reverbPreset').disabled=!editable;
   el('reverbEnabled').checked=draft.config.on===true;el('reverbEnabled').indeterminate=typeof draft.config.on!=='boolean';el('reverbEnabled').disabled=!editable;
   el('reverbTone').innerHTML=R.catalog.controls.map((c,i)=>`<label class="verb-pot" style="left:${potLeft(i)}%" title="${names[c.field]}"><span class="verb-sr">${names[c.field]}</span><span class="verb-dial" id="verb-dial-${c.field}"><span class="verb-ptr" id="verb-ptr-${c.field}" style="transform:rotate(${angle(c,draft.config[c.field])}deg)"></span><output id="verb-label-${c.field}">${esc(R.label(c.field,draft.config[c.field]))}</output></span><input id="verb-${c.field}" type="range" min="${c.minimum}" max="${c.maximum}" step="1" value="${draft.config[c.field]}" ${editable?'':'disabled'}></label>`).join('');
   el('reverbSends').innerHTML=Array.from({length:16},(_,i)=>{const ch=i+1,row=draft.sends[ch];return `<fieldset id="verb-send-${ch}" ${editable?'':'disabled'}><legend>${esc(R.sendLabel(snapshot,ch))}</legend><label>Send<output id="verb-send-value-${ch}">${esc(R.label('send',row.level))}</output><input id="verb-send-level-${ch}" type="range" min="0" max="96" step="1" value="${96-row.level}"></label><label>Pan<output id="verb-pan-value-${ch}">${esc(R.label('pan',row.pan))}</output><input id="verb-send-pan-${ch}" type="range" min="2" max="62" step="1" value="${row.pan}"></label></fieldset>`;}).join('');
   el('reverbReturns').innerHTML=returnNames.map((name,i)=>{const row=draft.returns[i];return `<fieldset id="verb-return-${i}" ${editable?'':'disabled'}><legend>${name}</legend><label>Return<output id="verb-return-value-${i}">${esc(R.label('return',row.level))}</output><input id="verb-return-level-${i}" type="range" min="0" max="90" step="1" value="${90-Math.min(row.level,90)}"></label><label class="reverb-check"><input id="verb-return-mute-${i}" type="checkbox" ${row.mute?'checked':''}>Mute</label></fieldset>`;}).join('');
   for(const c of R.catalog.controls){
    const input=el('verb-'+c.field),dial=el('verb-dial-'+c.field);input.oninput=()=>{draft.config[c.field]=Number(input.value);el('verb-label-'+c.field).textContent=R.label(c.field,draft.config[c.field]);spin(c);if(dragging)previewSoon();else preview();};
    // Vertical drag like the stock pot; the pointer tracks the mouse between values and lands on the value on release. Shift drags finely, the wheel steps by one.
    dial.onpointerdown=e=>{if(input.disabled||e.button)return;e.preventDefault();input.focus?.();let y0=e.clientY,v0=Number(input.value),fine=e.shiftKey;const span=c.maximum-c.minimum;let shown=v0;dragging=true;dial.setPointerCapture?.(e.pointerId);dial.onpointermove=m=>{if(m.shiftKey!==fine){fine=m.shiftKey;y0=m.clientY;v0=shown;}shown=nudge(c,v0+(y0-m.clientY)*span/(fine?1300:260));spin(c,shown);};dial.onpointerup=dial.onpointercancel=()=>{dial.onpointermove=null;dragging=false;cancelAnimationFrame(frame);frame=0;spin(c);preview();};};
    dial.onwheel=e=>{if(input.disabled)return;e.preventDefault();nudge(c,Number(input.value)+(e.deltaY<0?1:-1));};
   }
   for(let ch=1;ch<=16;ch++){el('verb-send-level-'+ch).oninput=()=>{draft.sends[ch].level=96-Number(el('verb-send-level-'+ch).value);el('verb-send-value-'+ch).textContent=R.label('send',draft.sends[ch].level);preview();};el('verb-send-pan-'+ch).oninput=()=>{draft.sends[ch].pan=Number(el('verb-send-pan-'+ch).value);el('verb-pan-value-'+ch).textContent=R.label('pan',draft.sends[ch].pan);preview();};}
   for(let i=0;i<4;i++){el('verb-return-level-'+i).oninput=()=>{draft.returns[i].level=90-Number(el('verb-return-level-'+i).value);el('verb-return-value-'+i).textContent=R.label('return',draft.returns[i].level);preview();};el('verb-return-mute-'+i).onchange=()=>{draft.returns[i].mute=el('verb-return-mute-'+i).checked;preview();};}
   preview();
  }
  window.showModal({title:'Auraverb',keepOpen:true,primary:editable?'Apply':'Close',body:`<div class="reverb-editor"><div id="reverbFace" class="verb-face"><label class="verb-preset" title="Preset"><span class="verb-sr">Preset</span><select id="reverbPreset"><option value="Custom">Custom</option>${R.catalog.factory.map(p=>`<option value="${esc(p.name)}">${esc(p.name)}</option>`).join('')}</select></label><button id="reverbImport" class="verb-art-btn verb-load" title="Import preset" aria-label="Import preset"></button><button id="reverbExport" class="verb-art-btn verb-save" title="Save current preset" aria-label="Save current preset"></button><div class="verb-meters" title="Auraverb input and output level, left and right"><span class="verb-meter-label">IN</span><span class="verb-meter-pair"><span class="verb-meter"><i id="verb-meter-in-0"></i></span><span class="verb-meter"><i id="verb-meter-in-1"></i></span></span><span class="verb-meter-label">OUT</span><span class="verb-meter-pair"><span class="verb-meter"><i id="verb-meter-out-0"></i></span><span class="verb-meter"><i id="verb-meter-out-1"></i></span></span></div><label class="verb-switch" title="Auraverb on/off"><input id="reverbEnabled" type="checkbox"><span class="verb-switch-art"></span><span class="verb-sr">Enabled</span></label><input id="reverbFile" type="file" accept=".auraverb,.json" hidden><div id="reverbTone" class="verb-pots"></div><p id="reverbRoom" class="verb-room"></p></div><details id="reverbSendDetails" open><summary>Sends · monitor mixer</summary><div id="reverbSends" class="reverb-grid"></div></details><details id="reverbReturnDetails" open><summary>Returns</summary><div id="reverbReturns" class="reverb-grid"></div></details><pre id="reverbReview" aria-label="Auraverb preview"></pre><p id="reverbStatus" role="status"></p><button id="reverbRecover" hidden>Review previous reverb setup</button></div>`,onMount:()=>{
   document.querySelector('.modal')?.classList?.add('reverb-modal');status=el('reverbStatus');document.querySelector('.modal-actions .primary').id='reverbApply';el('reverbPreset').disabled=!editable;
   el('reverbPreset').onchange=()=>{const selected=R.catalog.factory.find(p=>p.name===el('reverbPreset').value);if(selected){Object.assign(draft.config,R.preset(selected.document).config);render();}};
   el('reverbEnabled').onchange=()=>{draft.config.on=el('reverbEnabled').checked;preview();};
   el('reverbImport').onclick=()=>el('reverbFile').click();el('reverbFile').onchange=async()=>{try{const file=el('reverbFile').files?.[0];if(!file)return;if(file.size>65536)throw Error('Preset exceeds 64 KiB');const preset=R.parse(await file.text());if(generation!==token||el('reverbStatus')!==status)return;Object.assign(draft.config,R.preset(preset).config);render();status.textContent='Preset imported for review. Live settings are unchanged.';}catch(error){status.textContent=String(error.message||error);}};
   el('reverbExport').onclick=async()=>{try{const text=R.serialize(R.encode(snapshot));const path=await window.acDevice.exportSession(text,R.match(snapshot.read_hydration.reverb_config)==='Custom'?'Auraverb':R.match(snapshot.read_hydration.reverb_config));status.textContent='Current confirmed preset saved to '+path;}catch(error){status.textContent=String(error.message||error);}};
   el('reverbRecover').hidden=!recovery;el('reverbRecover').onclick=async()=>{try{const saved=await readRecovery();if(generation!==token||el('reverbStatus')!==status||!saved)return;window.SessionPanel.reviewReverbRecovery(saved);}catch(error){if(generation===token&&el('reverbStatus')===status)status.textContent=String(error.message||error);}};render();if(recoveryError)status.textContent='Saved reverb recovery could not be read: '+recoveryError;
   if(focus?.kind==='send')el('verb-send-'+focus.index)?.scrollIntoView?.({block:'center'});if(focus?.kind==='return')el('verb-return-'+focus.index)?.scrollIntoView?.({block:'center'});
  },onPrimary:async()=>{
   if(!editable){window.closeModal();return;}if(!plan||busy)return;busy=true;const selected=plan;el('reverbApply').disabled=true;document.querySelectorAll('.reverb-editor input,.reverb-editor select,.reverb-editor button').forEach(e=>e.disabled=true);
   const apply=external=>window.acDevice.applyReverb(selected,{cancelled:()=>generation!==token||el('reverbStatus')!==status||external?.cancelled?.(),onProgress:r=>{external?.onProgress?.(r);status.textContent=`${r.phase} · ${r.completed}/${r.total}`;},onBackup:async doc=>{if(!window.SessionPanel.saveReverbUndo)throw Error('Durable reverb recovery is unavailable');await window.SessionPanel.saveReverbUndo(doc);recovery=doc;}});
   try{const result=await window.SessionPanel.reverbOperation(apply);if(result.phase!=='complete')throw Error('Auraverb change was not confirmed');snapshot=await window.acDevice.sessionSnapshot();busy=false;plan=null;if(generation===token&&el('reverbStatus')===status){reset();render();status.textContent='Applied and confirmed. Previous reverb settings are saved for recovery.';}}
   catch(error){plan=null;status.textContent=String(error.message||error);}
   finally{busy=false;if(generation===token&&el('reverbStatus')===status){el('reverbRecover').disabled=false;el('reverbRecover').hidden=!recovery;}}
  }});
 }
 // Stock REVERB_IN and REVERB_OUT arrive in every frame, so these stay live whatever the bank is showing.
 function paintMeters(){
  const groups=window.state?.metering?.groups;
  for(const [group,key] of [['reverb_in','in'],['reverb_out','out']])for(const position of [0,1]){
   const mask=el(`verb-meter-${key}-${position}`);if(!mask)continue;
   const row=groups?.find(g=>g.id===group)?.meters?.find(m=>m.position===position);
   mask.style.transform=`scaleX(${1-(row?.level??0)})`;
  }
 }
 window.ReverbPanel={open,paintMeters};
})();
