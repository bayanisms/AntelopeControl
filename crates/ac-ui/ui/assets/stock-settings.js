/* Stock Discrete4 settings. Rendering never sends a command. */
(function(root,factory){const api=factory(root);if(typeof module==='object')module.exports=api;else root.StockSettings=api;})(typeof window==='object'?window:globalThis,function(root){
 'use strict';
 const frequencies=[1000,440],levels=[0,-6,-12,-18];
 const integer=(v,lo,hi)=>Number.isInteger(v)&&v>=lo&&v<=hi;
 function outputPosition(raw){return Math.max(0,Math.min(1,1-Number(raw)/96));}
 function outputRaw(position){if(!Number.isFinite(position)||position<0||position>1)throw Error('Invalid output position');return Math.round((1-position)*96);}
 function outputLabel(raw){return integer(raw,0,96)?`${raw===0?'':'-'}${raw} dB`:`Raw ${raw}`;}
 function oscillator(value){return value&&integer(value.freq_left,0,1)&&integer(value.freq_right,0,1)&&integer(value.level,0,3)&&[0,1,false,true].includes(value.mute_left)&&[0,1,false,true].includes(value.mute_right)?{...value}:null;}
 function render(){
  const doc=root.document;if(!doc)return;const state=root.state||{},native=root.acDevice?.isNative,ready=Boolean(root.__deviceControlReady),power=state.power_on,osc=oscillator(state.oscillator);
  const button=doc.getElementById('devicePower');if(button){button.disabled=!root.__deviceControlTransportReady||typeof power!=='boolean';button.textContent=power===false?'Wake':'Standby';}
  const main=doc.querySelector?.('.main');if(main)main.inert=Boolean(native&&(power===false||root.__sessionBusy));
  const topbar=doc.querySelector?.('.topbar');if(topbar)topbar.inert=Boolean(native&&root.__sessionBusy);
  const notice=doc.getElementById('standbyNotice');if(notice)notice.hidden=power!==false;
  const select=doc.getElementById('monitorReference');if(select){const known=integer(state.monitor_trim,0,6);select.disabled=!ready||power!==true||!known;if(doc.activeElement!==select)select.value=known?String(state.monitor_trim):'';}
  const edit=doc.getElementById('oscillatorEdit');if(edit)edit.disabled=!ready||!osc;
  const label=doc.getElementById('oscillatorStatus');if(label)label.textContent=osc?`1: ${frequencies[osc.freq_left]} Hz${osc.mute_left?' · muted':''} | 2: ${frequencies[osc.freq_right]} Hz${osc.mute_right?' · muted':''} | ${levels[osc.level]} dBFS`:'Oscillators unavailable';
 }
 async function power(){if(typeof root.state?.power_on!=='boolean')throw Error('Power state unavailable');await root.acDevice.setDevicePower(!root.state.power_on);render();}
 async function monitor(value){if(!integer(Number(value),0,6))throw Error('Monitor reference must be 14–20 dBu');try{await root.acDevice.setMonitorTrim(Number(value));}finally{render();}}
 function openOscillator(){
  const v=oscillator(root.state?.oscillator),epoch=root.state?.read_hydration_epoch;if(!v||!root.__deviceControlReady)throw Error('Live oscillator state unavailable');
  const options=(list,current,unit)=>list.map((n,i)=>`<option value="${i}" ${i===current?'selected':''}>${n} ${unit}</option>`).join('');
  root.showModal({title:'Oscillators',body:`<p>Two internal sources for the routing matrix.</p><label>Oscillator 1 <select id="oscillatorLeft">${options(frequencies,v.freq_left,'Hz')}</select></label><label><input type="checkbox" id="oscillatorMuteLeft" ${v.mute_left?'checked':''}>Mute 1</label><br><label>Oscillator 2 <select id="oscillatorRight">${options(frequencies,v.freq_right,'Hz')}</select></label><label><input type="checkbox" id="oscillatorMuteRight" ${v.mute_right?'checked':''}>Mute 2</label><br><label>Shared level <select id="oscillatorLevel">${options(levels,v.level,'dBFS')}</select></label>`,primaryText:'Apply',onPrimary:async()=>{
   if(!root.__deviceControlReady||root.state?.read_hydration_epoch!==epoch||['freq_left','freq_right','level','mute_left','mute_right'].some(k=>root.state?.oscillator?.[k]!==v[k]))throw Error('Device or oscillator state changed; reopen the editor');
   const get=id=>root.document.getElementById(id),value={freq_left:Number(get('oscillatorLeft').value),freq_right:Number(get('oscillatorRight').value),level:Number(get('oscillatorLevel').value),mute_left:get('oscillatorMuteLeft').checked,mute_right:get('oscillatorMuteRight').checked};
   if(!oscillator(value))throw Error('Invalid oscillator settings');await root.acDevice.setOscillator(value);render();
  }});
 }
 return Object.freeze({frequencies,levels,outputPosition,outputRaw,outputLabel,oscillator,render,power,monitor,openOscillator});
});
