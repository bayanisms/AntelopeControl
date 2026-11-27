/* Named stock mic editor. Preview is local; Apply uses the bounded RPC engine. */
(function(){
 'use strict';
 const M=window.MicControls,S=window.SessionWorkflows,D=window.SessionDocument,el=id=>document.getElementById(id);
 const esc=v=>String(v).replace(/[&<>"']/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
 let generation=0;
 async function open(channel){
  const token=++generation,native=Boolean(window.acDevice?.isNative);let snapshot;
  if(native)snapshot=await window.acDevice.sessionSnapshot();
  else snapshot={writes_enabled:false,transport_mode:'encode_only',device:{serial:'demo'},read_hydration:{mic_emulations:window.state.channels.slice(0,4).map(ch=>ch.emu),feature_mask:Array(200).fill(255)},decoded_0x73:{preamps:window.state.channels.slice(0,4).map(ch=>({type:ch.pre_type}))}};
  if(token!==generation)return;
  if(native&&(!snapshot.connected||snapshot.read_hydration?.device_epoch!==snapshot.device_epoch||snapshot.read_hydration?.fixture_origin))throw Error('Current mic state unavailable for this device generation');
  let rows=snapshot.read_hydration?.mic_emulations;if(rows?.length!==4)throw Error('Current mic state unavailable');
  const serial=snapshot.device.serial,key='ac-mic-history-v1-'+serial,recoveryKey='ac-mic-recovery-v1-'+serial;
  let history=null;try{const raw=window.localStorage?.getItem(key);if(raw&&raw.length<=65536)history=JSON.parse(raw);}catch(_){history=null;}
  try{history=M.remember(history,rows);}catch(_){history=M.remember(null,rows);}
  let flags;try{flags=M.features(snapshot.read_hydration.feature_mask);}catch(_){flags=null;}
  const editable=native&&snapshot.writes_enabled&&snapshot.transport_mode==='device_control'&&snapshot.read_hydration.progress?.phase==='ready';
  const cfg={target:rows[channel].target,channel_swap:Boolean(rows[channel].ch_swap)},draft=()=>M.selection(snapshot,channel,cfg.target,history);
  Object.assign(cfg,draft());cfg.bottom=M.selection(snapshot,0,4,history);cfg.top=M.selection(snapshot,2,4,history);
  let plan=null,busy=false,status=null,recovery=null,recoveryError=null;
  async function readRecovery(){
   const durable=await window.SessionPanel?.readRecovery?.(['inputs','phantom','mic','links']);
   if(durable){D.validate(durable);if(durable.source.device.serial!==serial)throw Error('Input recovery belongs to a different interface');return durable;}
   let raw;try{raw=window.localStorage?.getItem(recoveryKey);}catch(_){return null;}
   if(!raw)return null;const saved=D.parse(raw);if(saved.source.device.serial!==serial)throw Error('Input recovery belongs to a different interface');return saved;
  }
  try{recovery=await readRecovery();}catch(error){recoveryError=String(error.message||error);}
  if(token!==generation)return;
  function stageHistory(){const r=S.clone(rows);const set=(ch,v)=>r[ch]={target:cfg.target,emu_model:v.model,ch_swap:Number(cfg.channel_swap),pattern:v.pattern};if(cfg.target===4){set(0,cfg.bottom);set(2,cfg.top);}else if(cfg.target)set(channel,cfg);history=M.remember(history,r);}
  function preview(){
   if(!status)return;
   try{plan=editable?M.prepare(snapshot,channel,cfg,history):null;const ops=plan?.session.operations||[];
    el('micReview').textContent=editable?(ops.length?ops.map(op=>{const i=op.intent;if(i.type==='set_mic_emulation'){const m=M.model(i.target,i.model),family=M.families.find(f=>f.target===i.target);return `Input ${i.preamp+1}: ${family?.name||'Unknown'}${i.target?' · '+(m?.name||'Unknown model')+' · '+M.patternLabel(m,i.pattern):''}`;}if(i.type==='set_pre_gain')return `${op.label}: ${i.gain_raw} dB`;if(i.type==='set_pre_type')return `${op.label}: ${['Mic','Line','Instrument'][i.pre_type]}`;if(i.type==='set_pre_phantom')return `${op.label}: ${i.enabled?'48V on':'48V off'}`;return op.label;}).join('\n'):'Current mic settings already match'):'Observed mic state · editing requires a ready device with writes enabled';
    if(editable&&ops.length&&plan.power_inputs.length)el('micReview').textContent=`Mic emulation requires 48V on input${plan.power_inputs.length>1?'s':''} ${plan.power_inputs.map(ch=>ch+1).join(', ')}.\n`+el('micReview').textContent;
    el('micApply').disabled=!editable||busy||!ops.length;status.textContent='';
   }catch(error){plan=null;el('micApply').disabled=true;el('micReview').textContent='';status.textContent=String(error.message||error);}
  }
  function models(target,value){return (M.model(target,value)?'':`<option value="${value}" selected disabled>Unrecognized model ${value}</option>`)+window.MicCatalog.models.filter(m=>m.discrete4_supported&&m.target===target).map(m=>`<option value="${m.model}" ${m.model===value?'selected':''} ${M.enabled(flags,target,m.model)?'':'disabled'}>${esc((m.model===0?'Original · ':'')+m.name+(M.enabled(flags,target,m.model)?'':' · not enabled'))}</option>`).join('');}
  function graph(m,value){if(!m?.has_pattern||(m.min_pattern!==m.max_pattern&&(value<m.min_pattern||value>m.max_pattern)))return '';const points=M.polarPoints(m,value),path=kind=>points.map((p,i)=>`${i?'L':'M'}${(64+p[kind][0]*50).toFixed(3)},${(64+p[kind][1]*50).toFixed(3)}`).join(' ')+'Z';return `<svg viewBox="0 0 128 128" role="img" aria-label="Polar pattern ${esc(M.patternLabel(m,value))}" class="mic-polar"><circle cx="64" cy="64" r="50"/><path class="mic-polar-shape" d="${path('positive')}"/><path class="mic-polar-shape mic-polar-rear" d="${path('negative')}"/><text x="64" y="9" text-anchor="middle">FRONT</text></svg>`;}
  // Stock preview photos: the original body per family, otherwise the modelled mic (Quadro capsules have their own shots).
  function photo(m){if(!m)return '';const bars=Array.from({length:7},(_,i)=>`<path d="M26 ${32+i*14}h48" stroke="#8b929c" stroke-width="2"/>`).join('');return `<svg class="mic-photo" viewBox="0 0 100 260" role="img" aria-label="${esc(m.name)}"><rect x="18" y="14" width="64" height="108" rx="30" fill="#2a2f37" stroke="#59616d" stroke-width="2"/>${bars}<rect x="14" y="120" width="72" height="10" rx="3" fill="#59616d"/><path d="M20 130h60l-8 106H28z" fill="#1d2127" stroke="#3a414b" stroke-width="2"/><rect x="36" y="236" width="28" height="16" rx="2" fill="#3a414b"/></svg>`;}
  function capsule(prefix,label,value){const m=M.model(cfg.target,value.model),fixed=!m?.has_pattern||m.min_pattern===m.max_pattern;
   return `<fieldset><legend>${label}</legend><div class="mic-visual">${photo(m)}<div id="${prefix}Graph">${graph(m,value.pattern)}</div></div><label>Model<select id="${prefix}Model" ${editable?'':'disabled'}>${models(cfg.target,value.model)}</select></label>${fixed?`<p>${esc(M.patternLabel(m,value.pattern))}</p>`:`<label>Polar pattern<input id="${prefix}Pattern" type="range" min="${m.min_pattern}" max="${m.max_pattern}" step="1" value="${value.pattern}" ${editable?'':'disabled'}></label><p id="${prefix}PatternLabel">${esc(M.patternLabel(m,value.pattern))}</p>`}</fieldset>`;
  }
  function bindCapsule(prefix,value,ch){
   const select=el(prefix+'Model');if(select)select.onchange=()=>{stageHistory();value.model=Number(select.value);value.pattern=history.channels?.[ch]?.[cfg.target]?.patterns?.[value.model]??M.model(cfg.target,value.model).initial_pattern;render();};
   const slider=el(prefix+'Pattern');if(slider)slider.oninput=()=>{value.pattern=Number(slider.value);el(prefix+'PatternLabel').textContent=M.patternLabel(M.model(cfg.target,value.model),value.pattern);el(prefix+'Graph').innerHTML=graph(M.model(cfg.target,value.model),value.pattern);preview();};
  }
  function render(){
   const target=el('micTarget');target.innerHTML=(M.families.some(f=>f.target===cfg.target)?'':`<option value="${cfg.target}" selected disabled>Unsupported target ${cfg.target}</option>`)+M.families.map(f=>`<option value="${f.target}" ${f.target===cfg.target?'selected':''} ${f.target===0||M.enabled(flags,f.target)?'':'disabled'}>${esc(f.name+(f.target&&!M.enabled(flags,f.target)?' · not enabled':''))}</option>`).join('');target.value=String(cfg.target);target.disabled=!editable;
   el('micFields').innerHTML=cfg.target===0?'<p>Mic emulation is off. Preamp settings, 48V power and saved model preferences are retained.</p>':cfg.target===4?`<div class="mic-capsules">${capsule('micBottom','Bottom · inputs 1–2',cfg.bottom)}${capsule('micTop','Top · inputs 3–4',cfg.top)}</div><label>Stereo pattern<select id="micPreset" ${editable?'':'disabled'}><option value="">Custom / current</option>${['XY','MS','BL'].map(p=>`<option value="${p}">${p==='BL'?'Blumlein':p}</option>`).join('')}</select></label><button id="micSwapCapsules" ${editable?'':'disabled'}>Swap top / bottom models</button>`:capsule('micMain',cfg.target===1?`Front / rear · inputs ${(channel&~1)+1}–${(channel&~1)+2}`:`Input ${channel+1}`,cfg);
   if(cfg.target===4){bindCapsule('micBottom',cfg.bottom,0);bindCapsule('micTop',cfg.top,2);
    el('micPreset').onchange=()=>{if(!el('micPreset').value)return;try{const p=M.prepare(snapshot,channel,{...cfg,preset:el('micPreset').value},history);cfg.bottom={model:p.expected.mic[0].emu_model,pattern:p.expected.mic[0].pattern};cfg.top={model:p.expected.mic[2].emu_model,pattern:p.expected.mic[2].pattern};render();}catch(error){status.textContent=String(error.message||error);}};
    el('micSwapCapsules').onclick=()=>{[cfg.bottom,cfg.top]=[cfg.top,cfg.bottom];render();};
   }else if(cfg.target)bindCapsule('micMain',cfg,channel);
   el('micSwapRow').hidden=![1,4].includes(cfg.target);el('micSwap').checked=cfg.channel_swap;el('micSwap').disabled=!editable;preview();
  }
  window.showModal({title:`Mic emulation · input ${channel+1}`,keepOpen:true,primary:editable?'Apply':'Close',body:`<div class="mic-editor"><label>Microphone<select id="micTarget"></select></label><div id="micFields"></div><label id="micSwapRow"><input type="checkbox" id="micSwap"> Swap front / rear channels</label><pre id="micReview" aria-label="Mic change preview"></pre><p id="micStatus" role="status"></p><button id="micRecover" hidden>Review previous input setup</button></div>`,
   onMount:()=>{status=el('micStatus');const apply=document.querySelector('.modal-actions .primary');apply.id='micApply';
    el('micTarget').onchange=()=>{stageHistory();cfg.target=Number(el('micTarget').value);Object.assign(cfg,draft());cfg.bottom=M.selection(snapshot,0,4,history);cfg.top=M.selection(snapshot,2,4,history);render();};
    el('micSwap').onchange=()=>{cfg.channel_swap=el('micSwap').checked;preview();};
    el('micRecover').hidden=!recovery;el('micRecover').onclick=async()=>{try{const saved=await readRecovery();if(generation!==token||el('micStatus')!==status||!saved)return;window.SessionPanel.load(saved);window.closeModal();window.showTab?.('scenes');}catch(error){if(generation===token&&el('micStatus')===status)status.textContent=String(error.message||error);}};render();if(recoveryError)status.textContent='Saved input recovery could not be read: '+recoveryError;
   },onPrimary:async()=>{
    if(!editable){window.closeModal();return;}if(!plan||busy)return;busy=true;const selected=plan;el('micApply').disabled=true;
    const controls=[...document.querySelectorAll('.mic-editor input, .mic-editor select, .mic-editor button')];controls.forEach(e=>e.disabled=true);
    const apply=external=>window.acDevice.applyMicConfiguration(selected,{cancelled:()=>generation!==token||el('micStatus')!==status||external?.cancelled?.(),onProgress:r=>{external?.onProgress?.(r);status.textContent=`${r.phase} · ${r.completed}/${r.total}`;},onBackup:async doc=>{if(!window.SessionPanel?.saveInputUndo)throw Error('Durable input recovery is unavailable');await window.SessionPanel.saveInputUndo(doc);recovery=doc;}});
    try{const result=await (window.SessionPanel?.inputOperation?window.SessionPanel.inputOperation(apply):apply());
     if(result.phase!=='complete')throw Error('Mic configuration was not confirmed');
     try{window.localStorage?.setItem(key,JSON.stringify(result.history));}catch(_){/* The durable recovery is already saved; model preferences remain in memory. */}history=result.history;snapshot=await window.acDevice.sessionSnapshot();rows=snapshot.read_hydration.mic_emulations;
     flags=M.features(snapshot.read_hydration.feature_mask);plan=null;busy=false;if(generation===token&&el('micStatus')===status){render();status.textContent='Mic configuration applied and confirmed. Previous inputs are saved for recovery.';el('micRecover').hidden=false;}
    }catch(error){plan=null;status.textContent=String(error.message||error);}finally{busy=false;if(generation===token&&el('micStatus')===status){el('micRecover').disabled=false;el('micRecover').hidden=!recovery;}}
   }});
 }
 window.MicPanel={open};
})();
