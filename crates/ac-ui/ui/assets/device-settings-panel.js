/* Native device settings panel; rendering and preview issue no SETs. */
(function(root){
 'use strict';const E=()=>root.DeviceSettings,doc=()=>root.document;let plan=null,baseline=null,busy=false,proposal={},generation=0;
 const get=id=>doc().getElementById(id),message=text=>{const el=get('deviceSettingsMessage');if(el)el.textContent=text;};
 const current=()=>({rate:root.state?.sample_rate_idx,source:root.state?.sync_source_idx,brightness:root.state?.brightness,panning:root.state?.device_config_readbacks?.panning_law});
 const canChooseClock=()=>E().clockEditable({decoded_0x73:{sync_source:root.state?.sync_source_idx,locked:root.state?.clock_status?.locked,comp_present:root.state?.clock_status?.computer_present}});
 function rateText(){const s=root.state;if(s?.sync_source_idx===0)return E().label('rate',s.sample_rate_idx);const c=s?.clock_status,parts=[c?.frequency_low,c?.frequency_mid,c?.frequency_high];if(!parts.every(v=>Number.isInteger(v)&&v>=0&&v<=255))return 'External rate unavailable';const hz=parts[0]+parts[1]*256+parts[2]*65536;const present=[1,true].includes(c.locked)||(s.sync_source_idx===5&&[1,true].includes(c.computer_present));return !present?'External clock unlocked':hz>0?`${hz/1000} kHz`:'External rate unavailable';}
 const storageKey=()=>{if(!root.__deviceSerial)throw Error('Device identity unavailable');return `ac-device-settings-recovery-v1-${root.__deviceSerial}`;};
 const options=(key,values,value)=>values.map((_,i)=>`<option value="${i}" ${i===value?'selected':''}>${E().label(key,i)}</option>`).join('');
 function driverStatus(){const element=get('deviceSettingsDriverStatus');if(element)element.textContent=root.state?.driver_settings?.message||'Connection details unavailable.';}
 function live(){const v=current();const status=get('deviceSettingsStatus');if(status)status.textContent=`${E().label('source',v.source)} · ${rateText()}${canChooseClock()?'':' · USB clock is in use'}`;driverStatus();}
 function invalidate(){if(busy)return;plan=null;const btn=get('deviceSettingsPreview');if(btn)btn.textContent='Preview changes';message('Changes are local until Apply.');}
 function mount(){
  for(const key of ['source','rate','panning','brightness'])get(`deviceSettings-${key}`).onchange=()=>{
   if(busy)return;proposal[key]=Number(get(`deviceSettings-${key}`).value);if(key==='brightness')get('deviceSettingsBrightnessValue').textContent=`${proposal[key]} · pending`;
   if(key==='source'&&proposal.source!==0){delete proposal.rate;get('deviceSettings-rate').value=String(baseline.rate);}
   get('deviceSettings-rate').disabled=(proposal.source??baseline.source)!==0;invalidate();
  };
  get('deviceSettings-rate').disabled=baseline.source!==0;
  get('deviceSettings-source').disabled=!canChooseClock();
  const token=generation,status=get('deviceSettingsMessage'),serial=root.__deviceSerial;
  get('deviceSettingsRecovery').onclick=async()=>{
   try{
    let saved=await root.SessionPanel.readRecovery?.(['clock','settings']);
    if(!saved){try{saved=JSON.parse(root.localStorage?.getItem(storageKey())||'null');}catch(_){saved=null;}}
    if(generation!==token||get('deviceSettingsMessage')!==status)return;
    if(!saved){message('No device-settings recovery saved for this interface.');return;}
    if(saved.source?.device?.serial!==serial)throw Error('Device-settings recovery belongs to a different interface');
    root.SessionPanel.reviewDeviceSettingsRecovery(saved);
   }catch(error){if(generation===token&&get('deviceSettingsMessage')===status)message(error.message||String(error));}
  };live();
 }
 async function primary(){
  if(busy)return;const token=generation,status=get('deviceSettingsMessage'),active=()=>generation===token&&get('deviceSettingsMessage')===status;busy=true;get('deviceSettingsPreview').disabled=true;
  for(const key of ['source','rate','panning','brightness'])get(`deviceSettings-${key}`).disabled=true;
  try{
   if(!root.__deviceControlReady)throw Error('Device controls are unavailable');
   if(!plan){
    const next=await root.acDevice.prepareDeviceSettings(proposal);
    if(!active())return;
    if(root.SessionWorkflows.canonical(next.before)!==root.SessionWorkflows.canonical(baseline))throw Error('Device settings changed; reopen the editor');
    plan=next;message(next.session.operations.length?next.session.operations.map(o=>{const key={set_sync_source:'source',set_sample_rate:'rate',set_brightness:'brightness',set_panning_law:'panning'}[o.intent.type];return `${o.label}: ${E().label(key,o.before)} → ${E().label(key,o.expected)}`;}).join('\n'):'No changes.');get('deviceSettingsPreview').textContent='Apply changes';return;
   }
   const chosen=plan;const result=await root.SessionPanel.deviceSettingsOperation(options=>root.acDevice.applyDeviceSettings(chosen,{...options,cancelled:()=>!active()||options.cancelled?.(),onBackup:async saved=>{if(!root.SessionPanel.saveDeviceSettingsUndo)throw Error('Durable settings recovery is unavailable');await root.SessionPanel.saveDeviceSettingsUndo(saved);}}));
   if(!active())return;
   // window.state refreshes asynchronously; rebase on the daemon snapshot so the next preview does not see stale values.
   let fresh=null;try{fresh=(await root.acDevice.prepareDeviceSettings({})).before;}catch(_){fresh=null;}
   if(!active())return;
   plan=null;proposal={};baseline=E().validate(fresh||current());
   for(const key of ['source','rate','panning'])get(`deviceSettings-${key}`).value=String(baseline[key]);get('deviceSettings-brightness').value=String(Math.min(baseline.brightness,100));get('deviceSettingsBrightnessValue').textContent=String(baseline.brightness);
   get('deviceSettings-rate').disabled=baseline.source!==0;get('deviceSettingsPreview').textContent='Preview changes';message(`${result.completed} changes confirmed.`);live();
  }catch(error){if(active()){message(error.message||String(error));plan=null;get('deviceSettingsPreview').textContent='Preview changes';}}
  finally{if(active()){busy=false;get('deviceSettingsPreview').disabled=false;for(const key of ['panning','brightness'])get(`deviceSettings-${key}`).disabled=false;get('deviceSettings-source').disabled=!canChooseClock();get('deviceSettings-rate').disabled=(proposal.source??baseline.source)!==0;}}
 }
 function open(){
  if(!root.__deviceControlReady)throw Error('Device controls are unavailable');generation++;baseline=E().validate(current());proposal={};plan=null;busy=false;
  root.showModal({title:'Device settings',keepOpen:true,primary:'Preview changes',body:`<p id="deviceSettingsStatus"></p><p id="deviceSettingsDriverStatus" role="status"></p><p>Clock changes interrupt USB audio. External sources must provide a clock signal.</p><div class="modal-row"><label>Clock source</label><select id="deviceSettings-source">${options('source',E().catalog.clocks,baseline.source)}</select></div><div class="modal-row"><label>Internal sample rate</label><select id="deviceSettings-rate">${options('rate',E().catalog.rates,baseline.rate)}</select></div><div class="modal-row"><label>Panning law</label><select id="deviceSettings-panning">${options('panning',E().catalog.panning,baseline.panning)}</select></div><div class="modal-row"><label>Brightness <span id="deviceSettingsBrightnessValue">${baseline.brightness}</span></label><input id="deviceSettings-brightness" type="range" min="0" max="100" value="${Math.min(baseline.brightness,100)}"></div>${baseline.brightness>100?'<p>The stored brightness is retained until you move the slider.</p>':''}<pre id="deviceSettingsMessage" style="white-space:pre-wrap">Changes are local until Apply.</pre><button id="deviceSettingsRecovery">Review saved recovery</button>`,onMount:()=>{
   const button=doc().querySelector('.modal .primary');button.id='deviceSettingsPreview';mount();
  },onPrimary:primary});
 }
 function render(){for(const id of ['deviceSettingsEdit','deviceBrightnessEdit']){const button=get(id);if(button)button.disabled=!root.__deviceControlReady;}const sync=get('syncSrc');if(sync)sync.disabled=!root.__deviceControlReady||!canChooseClock();const rate=get('sampleRateStatus');if(rate)rate.textContent=root.state?.sample_rate_idx===undefined?'Sample rate unavailable':rateText();const brightness=get('deviceBrightnessStatus');if(brightness)brightness.textContent=root.state?.power_on==null?'Unavailable':String(root.state.brightness);driverStatus();}
 root.DeviceSettingsPanel=Object.freeze({open,render});
})(typeof window==='object'?window:globalThis);
