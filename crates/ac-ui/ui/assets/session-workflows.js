/* Explicit session conversion and bounded recall using typed, verified controls. */
(function(root,factory){
 const api=factory(typeof module==='object'?require('./session-document.js'):root.SessionDocument,typeof module==='object'?require('./session-catalog.js'):root.SessionCatalog,typeof module==='object'?require('./afx-ownership.js'):root.AfxOwnership);
 if(typeof module==='object')module.exports=api;else root.SessionWorkflows=api;
})(typeof window==='object'?window:globalThis,function(D,C,O){
 'use strict';
 const MAX_OPS=1024,MAX_MS=600000;
 const STOCK_SETTINGS='com.antelope.components.d4.settings';
 const OSCILLATOR_FIELDS=['freq_left','freq_right','level','mute_left','mute_right'];
 const SETTINGS_LEAVES={SubSettingsTrimmers:['monitor_trim','panning'],SubSettingsOscillators:OSCILLATOR_FIELDS,D4SettingsMisc:['thunderbolt','line_out_volume','line_out_mute'],SubSettingsVisual:['brightness']};
 const CATEGORIES={routing:'Routing',labels:'Channel names (local)',mixers:'Four mixers',reverb:'Reverb',inputs:'Input gain / type / polarity',mic:'Mic emulation',trims:'Monitor / line-output reference',outputs:'Output level / mute / dim',settings:'Panning / display / meters',afx:'AFX chains / parameters',links:'Preamp / mixer / AFX links',clock:'Clock and sample rate',phantom:'Phantom power',oscillator:'Oscillators'};
 const DEFAULTS=['routing','labels','mixers','reverb','inputs','mic','trims','outputs','settings','afx','links'];
 const rackEngine=()=>typeof module==='object'?require('./session-rack.js'):globalThis.SessionRack;
 const labelEngine=()=>typeof module==='object'?require('./routing-labels.js'):globalThis.RoutingLabels;
 const namesOnly=categories=>categories.length===1&&categories[0]==='labels';
 function localNames(snapshot){assert(!snapshot.local_read_errors?.routing_labels,'Saved channel names are unavailable');return labelEngine().normalize(snapshot.routing_labels||{channels:{},groups:{}});}
 const clone=v=>JSON.parse(JSON.stringify(v));
 const assert=(v,m)=>{if(!v)throw new Error(m);};
 const plain=v=>v!==null&&typeof v==='object'&&!Array.isArray(v);
 const integer=(v,lo,hi,label)=>{assert(Number.isInteger(v)&&v>=lo&&v<=hi,`Invalid ${label}`);return v;};
 const bool=(v,label)=>{assert([true,false,0,1].includes(v),`Invalid ${label}`);return Boolean(v);};
 function canonical(v){if(Array.isArray(v))return '['+v.map(canonical).join(',')+']';if(plain(v))return '{'+Object.keys(v).sort().map(k=>JSON.stringify(k)+':'+canonical(v[k])).join(',')+'}';return JSON.stringify(v);}
 const same=(a,b)=>canonical(a)===canonical(b);
 const project=(a,b)=>plain(b)?Object.fromEntries(Object.keys(b).map(k=>[k,project(a?.[k],b[k])])):a;
 const at=(o,path)=>path.split('/').slice(1).reduce((v,k)=>v?.[k],o);
 function bounded(value,depth=0,count={n:0}){
  assert(depth<=16&&++count.n<=32768,'Session structure exceeds budget');
  if(value===null||typeof value==='boolean')return;
  if(typeof value==='number'){assert(Number.isFinite(value),'Nonfinite session value');return;}
  if(typeof value==='string'){assert(value.length<=4096,'Session text exceeds budget');return;}
  assert(plain(value)||Array.isArray(value),'Invalid session structure');
  assert(Object.keys(value).length<=4096,'Too many session records');
  for(const [k,v]of Object.entries(value)){assert(!['__proto__','constructor','prototype'].includes(k)&&k.length<=128,'Invalid session key');bounded(v,depth+1,count);}
 }
 function validateStock(doc){
  bounded(doc);assert(plain(doc)&&doc.session_device_slug==='discrete4'&&plain(doc.session_components),'Expected a stock Discrete4 JSON session');
  assert(doc.session_version==='0.0.0','Unsupported stock session version');
  assert(Object.keys(doc.session_components).length<=256,'Too many stock components');
  for(const [id,c]of Object.entries(doc.session_components))assert(plain(c)&&c.cmp_id===id&&Object.hasOwn(c,'cmp_session_memento'),'Invalid stock component identity');
  return doc;
 }
 function validate(doc){return doc?.format==='antelopecontrol.observation'?D.validate(doc):validateStock(doc);}
 function parse(text){assert(typeof text==='string'&&new TextEncoder().encode(text).length<=D.MAX_BYTES,'Session exceeds 256 KiB');return validate(JSON.parse(text));}
 function serialize(doc){const text=JSON.stringify(validate(doc),null,2)+'\n';assert(new TextEncoder().encode(text).length<=D.MAX_BYTES,'Session exceeds 256 KiB');return text;}
 function identity(snapshot){return canonical(snapshot.device);}
 function ready(s,epoch=null,device=null,localOnly=false){
  assert(s?.connected===true&&(localOnly?['read_only','device_control'].includes(s.transport_mode):s.transport_mode==='device_control'&&s.writes_enabled===true),'Session recall requires a connected device with writes enabled');
  assert(typeof s.device_epoch==='string'&&/^[1-9][0-9]*$/.test(s.device_epoch)&&BigInt(s.device_epoch)<=18446744073709551615n,'Exact device epoch required');
  if(epoch!==null)assert(s.device_epoch===epoch&&identity(s)===device,'Device changed during session operation');
  if(!localOnly)assert(s.read_hydration?.device_epoch===s.device_epoch&&s.read_hydration.progress?.phase==='ready'&&!s.read_hydration.fixture_origin,'Current hardware hydration is not ready');
 }
 const sourceByUid=new Map(C.routing.source_groups.flatMap(g=>g.channels.map((ch,i)=>[ch.uniqueid,[g.wire_index??g.in_periph_id,i]])));
 // Source group indices are the wire peripheral IDs in the verified map.
 C.routing.source_groups.forEach((g,p)=>g.channels.forEach((ch,i)=>sourceByUid.set(ch.uniqueid,[p,i])));
 const destinationByUid=new Map(C.routing.destination_groups.flatMap(g=>g.channels.map((ch,i)=>[ch.uniqueid,[g.wire_index,i,g.group_id]])));
 function stockData(doc,baseLabels){
  validateStock(doc);const desired={},patches={},warnings=[];
  const monitor=value=>{integer(value,0,6,'monitor trim level');assert(desired.cyclic?.monitor_trim===undefined||desired.cyclic.monitor_trim===value,'Conflicting monitor reference in stock components');desired.cyclic??={};desired.cyclic.monitor_trim=value;};
  const afx=rackEngine().fromStock(doc);if(Object.keys(afx.chains).length)desired.afx_chains=afx.chains;if(Object.keys(afx.linkPatch).length)desired.afx_link_patch=afx.linkPatch;warnings.push(...afx.warnings);
  for(const [id,c]of Object.entries(doc.session_components)){
   if(id==='com.antelope.components.common.afx'||id.startsWith('com.antelope.components.common.afx#$#'))continue;
   const m=c.cmp_session_memento,template=C.templates[id];
   if(!template||c.cmp_version!==template.cmp_version){warnings.push(`${c.cmp_display_name||id}: component/version retained for inspection`);continue;}
   if(id==='com.antelope.components.common.routing'){
    assert(m.version===5&&Array.isArray(m.routing_matrix),'Unsupported routing memento');const used=new Set();
    for(const group of m.routing_matrix){assert(Array.isArray(group.channels),'Invalid routing channels');for(const ch of group.channels){
     const dest=destinationByUid.get(ch.uniqueid);if(!dest)continue;
     assert(dest[2]===group.group_id&&!used.has(ch.uniqueid),'Invalid or repeated routing destination');used.add(ch.uniqueid);
     if(ch.connected_to===null){warnings.push(`${ch.uniqueid}: unconnected stock destination left unchanged`);continue;}
     assert(sourceByUid.has(ch.connected_to),`Unknown stock source ${ch.connected_to}`);
     (patches[dest[0]]??={})[dest[1]]=clone(sourceByUid.get(ch.connected_to));
    }}
   }else if(id.startsWith('com.antelope.components.modelled_mixer#$#')){
    const bank=integer(Number(id.split('#$#')[1]),0,3,'mixer bank');assert(m.memento_ver===1&&m.data?.[0]?.length===1&&m.data?.[1]?.length===32,'Invalid stock mixer memento');
    (desired.mixers??={})[bank]=[...m.data[0],...m.data[1]].map(r=>({level:r.level,pan:r.pan,mute:bool(r.mute,'mixer mute'),solo:bool(r.solo,'mixer solo')}));
   }else if(id==='com.antelope.components.common.preamp'){
    assert(m.memento_ver===1&&m.data?.length===4,'Invalid stock preamp memento');desired.cyclic??={};desired.cyclic.preamps=clone(m.data);desired.cyclic.preamp_gains=m.data.map(r=>r.gain);
   }else if(id==='com.antelope.components.common.mic_emu'){
    assert(m.memento_ver===1&&m.data?.length===4,'Invalid mic-emulation memento');desired.mic_emulations=clone(m.data);
   }else if(id===STOCK_SETTINGS){
    assert(plain(m),'Invalid stock Settings memento');
    for(const [name,leaf]of Object.entries(m)){
     const fields=SETTINGS_LEAVES[name];if(!fields){warnings.push(`Stock Settings ${name}: unknown subpanel retained for inspection`);continue;}
     assert(plain(leaf)&&fields.every(k=>Object.hasOwn(leaf,k)),`Incomplete stock Settings ${name} memento`);
     if(Object.keys(leaf).some(k=>!fields.includes(k)))warnings.push(`Stock Settings ${name}: unknown keys retained for inspection`);
     if(name==='SubSettingsTrimmers'){monitor(leaf.monitor_trim);desired.panning_law=integer(leaf.panning,0,3,'stock panning law');}
     else if(name==='SubSettingsOscillators'){
      const oscillator={freq_left:integer(leaf.freq_left,0,1,'stock left oscillator frequency'),freq_right:integer(leaf.freq_right,0,1,'stock right oscillator frequency'),level:integer(leaf.level,0,3,'stock oscillator level'),mute_left:Number(bool(leaf.mute_left,'stock left oscillator mute')),mute_right:Number(bool(leaf.mute_right,'stock right oscillator mute'))};
      desired.cyclic??={};Object.assign(desired.cyclic,oscillator);
     }else if(name==='D4SettingsMisc'){
      assert(leaf.thunderbolt===null||Number.isInteger(leaf.thunderbolt)&&leaf.thunderbolt>=0&&leaf.thunderbolt<=2,'Invalid stock Thunderbolt latency metadata');
      warnings.push('Stock Thunderbolt latency metadata retained for inspection; no USB session recall mapping');
      desired.output_patch={5:{volume:integer(leaf.line_out_volume,0,96,'stock global Line Out attenuation'),mute:Number(bool(leaf.line_out_mute,'stock global Line Out mute'))}};
     }else{desired.cyclic??={};desired.cyclic.brightness=integer(leaf.brightness,0,100,'stock display brightness');}
    }
   }else if(id==='com.antelope.components.common.trim'){
    assert(Array.isArray(m)&&m.every(r=>plain(r)&&Number.isInteger(r.id)),'Invalid trim memento identity');
    const monitors=m.filter(r=>r.id===0);assert(monitors.length<=1,'Repeated monitor trim memento');
    if(monitors.length){const row=monitors[0];assert(plain(row.data)&&row.data.control===1,'Unsupported monitor trim control; only individual control 1 is mapped');
     assert(plain(row.channel_data)&&Array.isArray(row.channel_data.level)&&row.channel_data.level.length===1,'Invalid monitor trim level table');
     monitor(row.channel_data.level[0]);
    }
    desired.trim_configs=m.filter(r=>r.id===1).map(r=>({trim_id:1,control:r.data.control,levels:r.channel_data.level.map(v=>{assert(Number.isFinite(v)&&v>=0&&v<=6,'Invalid stock trim');const cents=Math.round(v*100);return {whole:Math.floor(cents/100),fract:cents%100};})}));
    if(m.some(r=>r.id!==0&&r.id!==1))warnings.push('ADC/unknown trim mementos retained; only monitor and line-output trim recall is mapped');
   }else if(id==='com.antelope.components.common.sample_rate'){
    desired.cyclic??={};desired.cyclic.base_index=m.rate;desired.cyclic.sync_source=m.source;
   }else if(id==='com.antelope.components.discrete4.monitor_headphones'){
    assert(Array.isArray(m)&&m.length===5,'Expected five stock output controls');desired.cyclic??={};desired.cyclic.volumes=m.map(r=>({volume:r.volume??r.gain,mute:r.mute,dim_on:r.dim}));
   }else if(id==='com.antelope.components.common.reverb'){
    assert(m.TYPE==='AURAVERB'&&m.VERSION===3,'Unsupported reverb memento');desired.reverb_config={};
    const gains=m.gains||m;for(const k of ['room_size','color','predelay','density','early_ref_gain','late_ref_delay','richness','reverb_time','reverb_level','on'])if(Object.hasOwn(gains,k))desired.reverb_config[k]=gains[k];
    desired.reverb_returns_patch=clone(m.returns||{});desired.reverb_return_mutes_patch=clone(m.returns_mutes||{});desired.reverb_sends_patch=clone(m.sends||{});desired.reverb_pans_patch=clone(m.pans||{});
   }else if(!id.startsWith('com.antelope.components.common.afx#$#')||m?.effects?.length)warnings.push(`${c.cmp_display_name||id}: preserved; no automatic component-to-wire mapping`);
  }
  const routing=doc.session_components['com.antelope.components.common.routing'];
  if(routing&&routing.cmp_version===C.templates['com.antelope.components.common.routing']?.cmp_version){const local=labelEngine().extractStock(doc,baseLabels||{channels:{},groups:{}});if(local!==null)desired.routing_labels=local;}
  return {desired,patches,warnings};
 }
 function observation(doc,snapshot){
  D.validate(doc);assert(doc.source.fixture_origin===null&&doc.source.transport_mode!=='fake_transport','Fixture observations cannot authorize a hardware recall');
  assert(canonical(doc.source.device)===identity(snapshot),'Session belongs to a different device');
  return {desired:clone(doc.observed),patches:{},warnings:Object.keys(doc.read_errors).map(k=>`${k}: saved read error`)};
 }
 function prepare(doc,snapshot,categories=DEFAULTS){
  validate(doc);assert(Array.isArray(categories)&&new Set(categories).size===categories.length&&categories.every(k=>Object.hasOwn(CATEGORIES,k)),'Invalid recall categories');ready(snapshot,null,null,namesOnly(categories));
  const selected=new Set(categories),data=doc.format?observation(doc,snapshot):namesOnly(categories)?{desired:{},patches:{},warnings:[]}:stockData(doc,snapshot.routing_labels),d=data.desired,r=snapshot.read_hydration||{},c=snapshot.decoded_0x73||{},ops=[],warnings=data.warnings;
  if(namesOnly(categories)&&!doc.format){const names=labelEngine().extractStock(doc,snapshot.routing_labels||{channels:{},groups:{}});if(names!==null)d.routing_labels=names;}
  if(d.afx_link_patch){d.stereo_links??={};d.stereo_links.afx=clone(r.stereo_links.afx);for(const [pair,v]of Object.entries(d.afx_link_patch))d.stereo_links.afx[pair]=v;}
  const rackPlan=selected.has('afx')?rackEngine().prepare(d,snapshot,selected.has('links')):null;
  if(rackPlan)ops.push({category:'afx',label:`Restore ${rackPlan.changed.length} AFX chains · ${rackPlan.steps} bounded steps`,command:'restore_afx_rack',rack_plan:rackPlan,before:rackPlan.originals,expected:rackPlan.desired});
  const add=(category,label,command,intent,path,expected)=>{
   if(!selected.has(category))return;
   const raw=at(snapshot,path);assert(raw!==undefined&&raw!==null,`${label}: current readback unavailable`);
   const before=project(raw,expected);assert(!canonical(before).includes('undefined'),`${label}: incomplete current readback`);
   if(intent.type==='set_brightness'&&Math.abs(before-expected)<=1)return;
   if(!same(before,expected)){
    assert(snapshot.control_commands?.includes(command),`${label}: control unavailable on this owner`);
    ops.push({category,label,command,intent,path,before,expected});
   }
  };
  const u8=(v,label)=>integer(v,0,255,label);
  // Input preflight happens before any transport action. Temporary emulation-off
  // records allow a mode/analog recall to use the same interlock as live edits.
  const inputModes=selected.has('inputs')&&d.cyclic?.preamps?d.cyclic.preamps:c.preamps;
  const ranges=[[-12,65],[-6,20],[0,40]],micBefore=clone(r.mic_emulations||[]),micOff=new Set(),micKeepOff=new Set(),modeWrites=new Set();
  const finalPreLinks=(selected.has('links')?d.stereo_links?.preamps:null)||r.stereo_links?.preamps;
  if(selected.has('inputs')&&d.cyclic?.preamp_gains){
   assert(d.cyclic.preamp_gains.length===4,'Incomplete gain table');
   d.cyclic.preamp_gains.forEach((v,ch)=>{const mode=inputModes?.[ch]?.type;assert(ranges[mode]&&(mode!==2||ch<2),'Invalid preamp mode/address');integer(v,...ranges[mode],`preamp ${ch+1} gain in dB`);});
  }
  if(selected.has('inputs')&&d.cyclic?.preamps)for(let ch=0;ch<4;ch++)assert(ranges[inputModes?.[ch]?.type]&&(inputModes[ch].type!==2||ch<2),'Instrument is available on inputs 1–2 only');
  for(let ch=0;ch<4;ch++){
   const desired=inputModes?.[ch],current=c.preamps?.[ch];
   const modeChange=selected.has('inputs')&&d.cyclic?.preamps&&desired?.type!==current?.type;
   const flagChange=(selected.has('inputs')&&d.cyclic?.preamps&&desired?.phase_inv!==current?.phase_inv)||(selected.has('phantom')&&d.cyclic?.preamps&&d.cyclic.preamps[ch].phantom!==current?.phantom);
   if(modeChange)modeWrites.add(ch);
   if(flagChange&&finalPreLinks?.[ch>>1]){
    const pair=[ch&~1,ch|1];
    if(pair.some(i=>micBefore[i]?.target)){
     assert(micBefore.length===4&&micBefore.every(v=>Number.isInteger(v.target)&&v.target<=5),'Complete known mic state required');
     (pair.some(i=>micBefore[i].target===4)?[0,1,2,3]:pair).forEach(i=>micOff.add(i));
    }
   }
   if((modeChange||flagChange)&&micBefore[ch]?.target){
    assert(micBefore.length===4&&micBefore.every(v=>Number.isInteger(v.target)&&v.target<=5),'Complete known mic state required');
    const target=micBefore[ch].target,group=target===4?[0,1,2,3]:target===1||r.stereo_links?.preamps?.[ch>>1]?[ch&~1,ch|1]:[ch];group.forEach(i=>micOff.add(i));if(modeChange)group.forEach(i=>micKeepOff.add(i));
   }
  }
  for(let pair=0;pair<2;pair++)if(finalPreLinks?.[pair]){
   if(modeWrites.has(pair*2)||modeWrites.has(pair*2+1)){modeWrites.add(pair*2);modeWrites.add(pair*2+1);}
  }
  const disableGroup=(ch,analog=true)=>{const target=micBefore[ch]?.target;if(!target)return;const group=target===4?[0,1,2,3]:target===1||(analog&&r.stereo_links?.preamps?.[ch>>1])?[ch&~1,ch|1]:[ch];group.forEach(i=>micOff.add(i));};
  for(const ch of modeWrites)disableGroup(ch);
  if(selected.has('mic')&&d.mic_emulations)for(let ch=0;ch<4;ch++)if(d.mic_emulations[ch].target!==micBefore[ch]?.target)disableGroup(ch,false);
  const finalMic=selected.has('mic')&&d.mic_emulations?d.mic_emulations:r.mic_emulations;
  if(selected.has('inputs')&&d.cyclic?.preamp_gains&&finalMic?.some(v=>v.target===4))assert(finalMic.every(v=>v.target===4)&&d.cyclic.preamp_gains.every(v=>v===d.cyclic.preamp_gains[0]),'Quadro preamp targets/gains must agree');
  for(const ch of micOff){const before=micBefore[ch],expected={...before,target:0};
   if(before.target!==0){assert(snapshot.control_commands?.includes('set_mic_emulation'),'Mic emulation control unavailable');ops.push({category:'inputs',preamp_stage:'off',label:`Disable mic emulation ${ch+1} before input recall`,command:'set_mic_emulation',intent:{type:'set_mic_emulation',preamp:ch,target:0,model:expected.emu_model,channel_swap:Boolean(expected.ch_swap),pattern:expected.pattern},path:`/read_hydration/mic_emulations/${ch}`,before:clone(before),expected});}
  }
  // Link state is applied first. Linked pairs must have compatible target data.
  if(selected.has('links'))for(const [family,count]of [['preamps',2],['mixer',64],['afx',18]]){
   const rows=d.stereo_links?.[family];if(!rows)continue;assert(rows.length===count,'Incomplete stereo-link table');
   rows.forEach((v,i)=>{if(family==='afx'&&rackPlan?.pairs.includes(i))return;add('links',`${family} link ${i+1}`,'set_stereo_link',{type:'set_stereo_link',family,record:i,linked:bool(v,'stereo link')},`/read_hydration/stereo_links/${family}/${i}`,bool(v,'stereo link'));});
  }
  const links=family=>(selected.has('links')?d.stereo_links?.[family]:null)||r.stereo_links?.[family];
  // A links-only recall cannot silently join incompatible channels. Explicit
  // pair editors prepare the stock source copy and include its data categories.
  if(selected.has('links'))for(let pair=0;pair<2;pair++)if(d.stereo_links?.preamps?.[pair]&&!r.stereo_links?.preamps?.[pair]){
   const a=pair*2,b=a+1,gains=selected.has('inputs')&&d.cyclic?.preamp_gains?d.cyclic.preamp_gains:c.preamp_gains;
   assert(inputModes?.[a]?.type===inputModes?.[b]?.type&&inputModes?.[a]?.phase_inv===inputModes?.[b]?.phase_inv&&gains?.[a]===gains?.[b],'Preamp link targets differ; use Copy left and link or include matching input settings');
   const flags=selected.has('phantom')&&d.cyclic?.preamps?d.cyclic.preamps:c.preamps;assert(flags?.[a]?.phantom===flags?.[b]?.phantom,'Preamp link power targets differ; use Copy left and link');
   for(const field of ['hpf','zero_cross'])assert(c.preamps?.[a]?.[field]===c.preamps?.[b]?.[field],'Preamp link has incompatible hidden settings');
   assert(same(finalMic?.[a],finalMic?.[b]),'Preamp link mic targets differ; use Copy left and link or include matching mic settings');
  }
  if(selected.has('links'))for(let pair=0;pair<64;pair++)if(d.stereo_links?.mixer?.[pair]&&!r.stereo_links?.mixer?.[pair]){
   const bank=Math.floor(pair/16),a=(pair%16)*2+1,rows=selected.has('mixers')&&d.mixers?.[bank]?d.mixers[bank]:r.mixers?.[bank];
   assert(rows?.length===33&&['level','mute','solo'].every(k=>rows[a][k]===rows[a+1][k]),'Mixer link targets differ; use Copy left and link or include matching mixer settings');
  }
  if(selected.has('links')&&d.stereo_links?.afx)for(let pair=0;pair<18;pair++)if(d.stereo_links.afx[pair]&&!r.stereo_links.afx[pair]&&!rackPlan?.pairs.includes(pair)){
   const first=pair*2,left=r.afx_strips[first],right=r.afx_strips[first+1];assert(r.afx_addressed?.includes(first)&&r.afx_addressed?.includes(first+1),'AFX link recall requires addressed chains');
   assert(left?.length===4&&right?.length===4&&same(left.map(s=>s.type_id),right.map(s=>s.type_id)),'AFX link recall requires matching chain types; use Copy left and link first');
   left.forEach((slot,i)=>{if(!slot.type_id)return;const target=(strip,current)=>selected.has('afx')&&d.afx_addressed?.includes(strip)&&d.afx_strips?.[strip]?.[i]?.type_id===current.type_id?d.afx_configs?.[`${current.type_id}#${d.afx_strips[strip][i].inst}`]:r.afx_configs?.[`${current.type_id}#${current.inst}`];
    const a=target(first,slot),b=target(first+1,right[i]);assert(a&&b&&same(a,b),'AFX link targets differ; include matching AFX parameters or use Copy left and link');});
  }

  if(selected.has('inputs')&&d.cyclic?.preamps)for(let i=0;i<4;i+=2)if(links('preamps')?.[i/2])for(const key of ['type','phase_inv'])assert(d.cyclic.preamps[i]?.[key]===d.cyclic.preamps[i+1]?.[key],'Linked preamp targets differ; change link selection');
  if(selected.has('inputs')&&d.cyclic?.preamp_gains)for(let i=0;i<4;i+=2)if(links('preamps')?.[i/2])assert(d.cyclic.preamp_gains[i]===d.cyclic.preamp_gains[i+1],'Linked preamp gains differ; change link selection');
  if(selected.has('phantom')&&d.cyclic?.preamps)for(let i=0;i<4;i+=2)if(links('preamps')?.[i/2])assert(d.cyclic.preamps[i]?.phantom===d.cyclic.preamps[i+1]?.phantom,'Linked phantom targets differ');
  if(selected.has('mixers'))for(const [bank,rows]of Object.entries(d.mixers||{})){
   integer(Number(bank),0,3,'mixer bank');assert(rows.length===33,'Mixer requires master and 32 inputs');
   assert(['pan','mute','solo'].every(k=>rows[0][k]===r.mixers?.[bank]?.[0]?.[k]),'Mixer master supports level only; preserve its observed pan/mute/solo');
   for(let i=1;i<33;i+=2)if(links('mixer')?.[Number(bank)*16+(i-1)/2])for(const k of ['level','mute','solo'])assert(rows[i][k]===rows[i+1][k],'Linked mixer targets differ; include the saved link settings');
   rows.forEach((row,ch)=>{const level=row.level===96?96:integer(row.level,0,90,'mixer attenuation'),pan=integer(row.pan,2,62,'mixer pan'),muted=bool(row.mute,'mute'),soloed=bool(row.solo,'solo');add('mixers',`Mixer ${Number(bank)+1} ${ch===0?'master':'input '+ch}`,'set_mixer',{type:'set_mixer',mixer:Number(bank),channel:ch,level,pan,muted,soloed},`/read_hydration/mixers/${bank}/${ch}`,{level,pan,mute:muted,solo:soloed});});
  }
  if(selected.has('routing')){
   const patches=clone(data.patches);
   for(const [bank,rows]of Object.entries(d.routing_banks||{})){
    const group=C.routing.destination_groups[integer(Number(bank),0,13,'routing bank')];assert(rows.length===64,'Incomplete saved routing bank');patches[bank]=Object.fromEntries(rows.slice(0,group.channels.length).map((v,i)=>[i,[v.in_periph_id,v.in_chann]]));
   }
   for(const [bank,patch]of Object.entries(patches)){
    const current=r.routing_banks?.[bank];assert(current?.length===64,'Current routing bank unavailable');const width=C.routing.destination_groups[Number(bank)].channels.length;
    const assignments=current.slice(0,32).map(v=>[v.in_periph_id,v.in_chann]);
    for(const [index,pair]of Object.entries(patch)){integer(Number(index),0,width-1,'routing entry');const group=C.routing.source_groups[integer(pair[0],0,C.routing.source_groups.length-1,'source peripheral')];integer(pair[1],0,group.channels.length-1,'source channel');assignments[index]=clone(pair);}
    add('routing',`Routing ${C.routing.destination_groups[Number(bank)].group_name}`,'set_routing_bank',{type:'set_routing',bank_idx:Number(bank),assignments},`/read_hydration/routing_banks/${bank}`,assignments.map(([in_periph_id,in_chann])=>({in_periph_id,in_chann})).concat(current.slice(32)));
   }
  }
  const cy=d.cyclic||{};
  if(selected.has('inputs')){
   if(cy.preamp_gains){const type='set_pre_gain';assert(cy.preamp_gains.length===4,'Incomplete gain table');cy.preamp_gains.forEach((gain_raw,channel)=>{
    const path=`/decoded_0x73/preamp_gains/${channel}`,intent={type,channel,gain_raw:integer(gain_raw,-128,127,'input gain')};
    if(modeWrites.has(channel)){assert(snapshot.control_commands?.includes(type),'Preamp gain control unavailable');ops.push({category:'inputs',preamp_stage:'gain',label:`Preamp ${channel+1} gain after mode change`,command:type,intent,path,before:c.preamp_gains[channel],expected:gain_raw});}
    else add('inputs',`preamp_gains ${channel+1}`,type,intent,path,gain_raw);
   });}
   if(cy.preamps){assert(cy.preamps.length===4,'Incomplete preamp table');cy.preamps.forEach((row,channel)=>{
    add('inputs',`Preamp ${channel+1} type`,'set_pre_type',{type:'set_pre_type',channel,pre_type:integer(row.type,0,2,'preamp type')},`/decoded_0x73/preamps/${channel}/type`,row.type);
    add('inputs',`Preamp ${channel+1} polarity`,'set_pre_phase',{type:'set_pre_phase',channel,inverted:bool(row.phase_inv,'polarity')},`/decoded_0x73/preamps/${channel}/phase_inv`,Number(bool(row.phase_inv,'polarity')));
    for(const key of ['hpf','zero_cross'])if(row[key]!==undefined&&row[key]!==c.preamps?.[channel]?.[key])warnings.push(`Preamp ${channel+1} ${key}: no mapped setter; left unchanged`);
   });}
  }
  if(selected.has('phantom')&&cy.preamps)cy.preamps.forEach((row,channel)=>add('phantom',`Preamp ${channel+1} phantom power`,'set_pre_phantom',{type:'set_pre_phantom',channel,enabled:bool(row.phantom,'phantom')},`/decoded_0x73/preamps/${channel}/phantom`,Number(bool(row.phantom,'phantom'))));
  if(selected.has('clock')){
   const source=integer(cy.sync_source??c.sync_source,0,5,'clock source');
   if(cy.sync_source!==undefined)add('clock','Clock source','set_sync_source',{type:'set_sync_source',index:source},'/decoded_0x73/sync_source',source);
   if(cy.base_index!==undefined){integer(cy.base_index,0,6,'sample rate');if(source===0)add('clock','Sample rate','set_samp_rate',{type:'set_sample_rate',index:cy.base_index},'/decoded_0x73/base_index',cy.base_index);else if(cy.base_index!==c.base_index)warnings.push('External clock determines sample rate; saved internal rate left unchanged');}
  }
  if(selected.has('outputs')&&cy.volumes){assert(cy.volumes.length>=5,'Five outputs required');cy.volumes.slice(0,6).forEach((row,output)=>{
   add('outputs',`Output ${output+1} volume`,'set_volume',{type:'set_volume',output,volume:integer(row.volume,0,96,'output attenuation')},`/decoded_0x73/volumes/${output}/volume`,row.volume);
   for(const [key,type,arg]of [['mute','set_output_mute','muted'],...(output<5?[['dim_on','set_output_dim','dimmed']]:[])])add('outputs',`Output ${output+1} ${key}`,type,{type,output,[arg]:bool(row[key],key)},`/decoded_0x73/volumes/${output}/${key}`,Number(bool(row[key],key)));
  });}
  if(selected.has('outputs')&&d.output_patch?.[5]){const row=d.output_patch[5];
   add('outputs','Global Line Out volume','set_volume',{type:'set_volume',output:5,volume:row.volume},'/decoded_0x73/volumes/5/volume',row.volume);
   add('outputs','Global Line Out mute','set_output_mute',{type:'set_output_mute',output:5,muted:Boolean(row.mute)},'/decoded_0x73/volumes/5/mute',row.mute);
  }
  if(selected.has('mic')&&d.mic_emulations){assert(d.mic_emulations.length===4,'Four mic records required');d.mic_emulations.forEach((row,preamp)=>{
   const expected={target:u8(row.target,'target'),emu_model:u8(row.emu_model,'model'),ch_swap:Number(bool(row.ch_swap,'channel swap')),pattern:u8(row.pattern,'pattern')};
   const before=micOff.has(preamp)?{...micBefore[preamp],target:0}:r.mic_emulations?.[preamp];
   assert(before,'Current mic state unavailable');
   if(!same(before,expected)){(typeof module==='object'?require('./mic-controls.js'):globalThis.MicControls).validateRow(expected,snapshot,preamp,inputModes?.[preamp]?.type);assert(snapshot.control_commands?.includes('set_mic_emulation'),'Mic emulation control unavailable');ops.push({category:'mic',label:`Mic emulation ${preamp+1}`,command:'set_mic_emulation',intent:{type:'set_mic_emulation',preamp,target:expected.target,model:expected.emu_model,channel_swap:Boolean(expected.ch_swap),pattern:expected.pattern},path:`/read_hydration/mic_emulations/${preamp}`,before:clone(before),expected});}
  });}
  if(!selected.has('mic'))for(const preamp of micOff)if(!micKeepOff.has(preamp)&&micBefore[preamp].target){
   const expected=clone(micBefore[preamp]);ops.push({category:selected.has('inputs')?'inputs':'phantom',preamp_stage:'restore',label:`Restore mic emulation ${preamp+1} after input recall`,command:'set_mic_emulation',intent:{type:'set_mic_emulation',preamp,target:expected.target,model:expected.emu_model,channel_swap:Boolean(expected.ch_swap),pattern:expected.pattern},path:`/read_hydration/mic_emulations/${preamp}`,before:{...expected,target:0},expected});
  }
  if(selected.has('trims')&&d.trim_configs){const row=d.trim_configs.find(v=>v.trim_id===1);if(row){assert(row.levels.length===4,'Four trims required');const levels_centi_db=row.levels.map(v=>integer(integer(v.whole,0,6,'trim whole')*100+integer(v.fract,0,99,'trim fraction'),0,600,'trim'));const control=integer(row.control,0,1,'trim mode');add('trims','Four line-output trims','set_line_out_trim',{type:'set_line_out_trim',control,levels_centi_db},'/read_hydration/trim_configs/0',{trim_id:1,control,levels:clone(row.levels)});}}
  if(selected.has('trims')&&cy.monitor_trim!==undefined)add('trims','Monitor reference','set_monitor_trim',{type:'set_monitor_trim',attenuation_db:integer(cy.monitor_trim,0,6,'monitor trim')},'/decoded_0x73/monitor_trim',cy.monitor_trim);
  if(selected.has('oscillator')&&OSCILLATOR_FIELDS.every(k=>cy[k]!==undefined)){
   const expected={freq_left:integer(cy.freq_left,0,1,'left frequency'),freq_right:integer(cy.freq_right,0,1,'right frequency'),level:integer(cy.level,0,3,'oscillator level'),mute_left:Number(bool(cy.mute_left,'left mute')),mute_right:Number(bool(cy.mute_right,'right mute'))};
   add('oscillator','Oscillators','set_oscillator',{type:'set_oscillator',...expected,mute_left:Boolean(expected.mute_left),mute_right:Boolean(expected.mute_right)},'/decoded_0x73',expected);
  }
  if(selected.has('settings')){
   if(d.panning_law!==undefined&&d.panning_law!==null)add('settings','Panning law','set_panning_law',{type:'set_panning_law',panning:integer(d.panning_law,0,3,'panning law')},'/read_hydration/panning_law',d.panning_law);
   if(cy.brightness!==undefined)add('settings','Display brightness','set_brightness',{type:'set_brightness',value:u8(cy.brightness,'brightness')},'/decoded_0x73/brightness',cy.brightness);
  }
  if(selected.has('reverb')){
   const R=typeof module==='object'?require('./reverb-controls.js'):globalThis.ReverbControls;
   if(d.reverb_config){const expected={...r.reverb_config,...d.reverb_config,mixer_id:0};const intent={type:'set_reverb_config',mixer_id:0};for(const k of ['room_size','color','predelay','density','early_ref_gain','late_ref_delay','richness','reverb_time','reverb_level'])intent[k]=u8(expected[k],k);intent.on=bool(expected.on,'reverb enable');expected.on=Number(intent.on);R.validateConfig(expected);add('reverb','Auraverb configuration','set_reverb_config',intent,'/read_hydration/reverb_config',expected);}
   const returns=clone(d.reverb_returns||r.reverb_returns||[]);for(const [i,v]of Object.entries(d.reverb_returns_patch||{})){integer(Number(i),0,3,'return');assert(returns[i],'Reverb return unavailable');returns[i].level=v;if(Object.hasOwn(d.reverb_return_mutes_patch||{},i))returns[i].mute=d.reverb_return_mutes_patch[i];}
   if(d.reverb_returns||d.reverb_returns_patch)returns.forEach((row,mixer_id)=>{assert(mixer_id<4,'Invalid return count');R.validateReturn(row);const level=row.level,muted=bool(row.mute,'return mute');add('reverb',`Reverb return ${mixer_id+1}`,'set_reverb_return',{type:'set_reverb_return',mixer_id,level,muted},`/read_hydration/reverb_returns/${mixer_id}`,{level,mute:muted});});
   const sends=clone(d.reverb_sends||r.reverb_sends||[]);for(const [i,v]of Object.entries(d.reverb_sends_patch||{})){const wire=integer(Number(i),0,15,'send index')+1;assert(sends[wire],'Reverb send unavailable');sends[wire].level=v;if(Object.hasOwn(d.reverb_pans_patch||{},i))sends[wire].pan=d.reverb_pans_patch[i];}
   if(d.reverb_sends||d.reverb_sends_patch)for(let channel=1;channel<=16;channel++){const row=sends[channel];assert(row,'Reverb send unavailable');R.validateSend(row);assert(['mute','solo'].every(k=>Boolean(row[k])===Boolean(r.reverb_sends?.[channel]?.[k])),'Auraverb sends expose level and pan only; preserve observed mute/solo');const level=row.level,pan=row.pan,muted=bool(row.mute,'send mute'),soloed=bool(row.solo,'send solo');add('reverb',`Reverb send ${channel}`,'set_reverb_send',{type:'set_reverb_send',mixer_id:0,channel,level,pan,muted,soloed},`/read_hydration/reverb_sends/${channel}`,{level,pan,mute:muted,solo:soloed});}
  }
  if(selected.has('afx')&&d.afx_strips&&!rackPlan){
   for(let strip=0;strip<36;strip+=2)if(links('afx')?.[strip/2]&&d.afx_addressed?.includes(strip)&&d.afx_addressed?.includes(strip+1)&&d.afx_strips[strip]&&d.afx_strips[strip+1]){
    const left=d.afx_strips[strip],right=d.afx_strips[strip+1];assert(same(left.map(s=>s.type_id),right.map(s=>s.type_id)),'Linked AFX target chains differ');
    left.forEach((slot,index)=>{if(slot.type_id){const a=d.afx_configs?.[`${slot.type_id}#${slot.inst}`],b=d.afx_configs?.[`${slot.type_id}#${right[index].inst}`];if(a&&b)assert(same(a,b),'Linked AFX target parameters differ');}});
   }
   const used=new Set();
   for(const [strip,slots]of Object.entries(d.afx_strips)){
    if(!d.afx_addressed?.includes(Number(strip))){if(slots.some(s=>s.type_id))warnings.push(`AFX ${strip}: unconfirmed saved address omitted`);continue;}
    assert(r.afx_addressed?.includes(Number(strip)),`AFX ${strip}: explicit rack read required`);
    const current=r.afx_strips[strip];assert(same(slots.map(v=>v.type_id),current?.map(v=>v.type_id)),`AFX strip ${strip} has a different chain; load its .afx preset first`);
    slots.forEach((slot,index)=>{
     if(!slot.type_id)return;const type_id=slot.type_id,meta=C.metadata[type_id],config=d.afx_configs?.[`${type_id}#${slot.inst}`],inst_id=current[index].inst,key=`${type_id}#${inst_id}`;
     if(used.has(key))return;used.add(key);
     if(!meta||!config){warnings.push(`AFX ${strip} slot ${index+1}: parameters unavailable; retained`);return;}
     assert(r.afx_configs?.[key],`AFX ${key}: explicit parameter read required`);
     const addConfig=(values,suffix='')=>{const expected={};for(const [name,kind,min,max]of meta.fields){const raw=values[name];const value=kind==='float'?(assert(Number.isFinite(raw)&&raw>=min&&raw<=max,`Invalid AFX ${name}`),Math.fround(raw)):integer(raw,min,max,`AFX ${name}`);expected[name]=min<0&&['ubyte','uint8'].includes(kind)&&value<0?value+256:value;}
      if(type_id===1)delete expected.strip_id;
      add('afx',`AFX ${strip} slot ${index+1}${suffix}`,type_id===4?'set_cabinet_conf':'set_afx_conf',type_id===4?{type:'set_cabinet_conf',inst_id,values}:{type:'set_afx_conf',plugin:meta.stem,inst_id,values},`/read_hydration/afx_configs/${key}${type_id===1?'/biquads/'+values.strip_id:''}`,expected);};
     if(type_id===1){assert(config.biquads?.length===5,'Five ClearQ bands required');config.biquads.forEach((v,i)=>addConfig({strip_id:i,...v},` band ${i+1}`));}
     else addConfig(Object.fromEntries(meta.fields.map(([field,kind,min])=>{let value=config[field];if(min<0&&['ubyte','uint8'].includes(kind)&&value>127)value-=256;return [field,value];})));
     if([0,1].includes(config.enabled))add('afx',`AFX ${strip} slot ${index+1} bypass`,'set_afx_bypass',{type:'set_afx_bypass',type_id,inst_id,bypassed:!config.enabled},`/read_hydration/afx_configs/${key}/enabled`,config.enabled);
    });
   }
  }
  if(selected.has('labels')&&d.routing_labels!==undefined){
   const before=localNames(snapshot),expected=labelEngine().normalize(d.routing_labels);
   if(!same(before,expected))ops.push({category:'labels',label:'Channel names · saved on this computer',command:'routing_labels',local_labels:true,before,expected});
  }
  const priority=op=>op.local_labels?12:op.category==='clock'?0:op.preamp_stage==='off'?0.5:op.preamp_stage==='restore'?4:op.preamp_stage==='gain'?6:op.category==='links'?(op.intent.family==='afx'&&op.intent.linked?10:1):op.rack_plan?8:op.intent?.type==='set_pre_type'?2:op.category==='outputs'?9:3;
  ops.sort((a,b)=>priority(a)-priority(b));
  for(const op of ops)if(!op.local_labels)O.requireIntent(snapshot,op.intent,C.metadata);
  assert(ops.length<=MAX_OPS,'Session exceeds recall operation budget');
  return {version:1,device_epoch:snapshot.device_epoch,device:clone(snapshot.device),categories:clone(categories),operations:ops,warnings:[...new Set(warnings)],saved:clone(doc),review_key:canonical(ops)};
 }
 function preparePreampMode(snapshot,channel,kind){
  integer(channel,0,3,'preamp channel');integer(kind,0,2,'preamp type');assert(kind!==2||channel<2,'Instrument is available on inputs 1–2 only');
  const doc=D.capture(snapshot,'Change input mode'),previous=doc.observed.cyclic.preamps[channel].type,mic=snapshot.read_hydration?.mic_emulations,linked=snapshot.read_hydration?.stereo_links?.preamps;
  assert(mic?.length===4&&linked?.length===2,'Current preamp and mic state required');
  doc.observed.cyclic.preamps[channel].type=kind;delete doc.observed.cyclic.preamp_gains;
  const categories=['inputs'];
  if(previous===kind)return prepare(doc,snapshot,categories);
  if(mic[channel].target){
   const group=mic[channel].target===4?[0,1]:[channel>>1];
   for(const pair of group)doc.observed.stereo_links.preamps[pair]=false;
   categories.push('links');
  }else if(linked[channel>>1])doc.observed.cyclic.preamps[channel^1].type=kind;
  return prepare(doc,snapshot,categories);
 }
 async function execute(plan,transport,options={}){
  plan=clone(plan);assert(plan.version===1,'Unsupported recall plan');
  const verify=s=>ready(s,plan.device_epoch,canonical(plan.device),namesOnly(plan.categories));
  const deadline=Date.now()+MAX_MS,report={phase:'running',completed:0,total:plan.operations.length,receipts:[],error:null};
  const notify=()=>options.onProgress?.(clone(report));let current=await transport.snapshot();verify(current);
  const modeGains=new Map();let clockRateBefore;
  const fresh=prepare(plan.saved,current,plan.categories);assert(fresh.review_key===plan.review_key,'Settings changed since preview; review a new recall plan');
  await options.onBackup?.(D.capture(current,'Before session recall'));
  assert(!options.cancelled?.(),'Recall cancelled');assert(Date.now()<deadline,'Recall deadline reached');
  current=await transport.snapshot();verify(current);
  assert(prepare(plan.saved,current,plan.categories).review_key===fresh.review_key,'Settings changed while saving recovery; review a new recall plan');notify();
  try{
   for(const op of fresh.operations){
    assert(!options.cancelled?.(),'Recall cancelled');assert(Date.now()<deadline,'Recall deadline reached');
    current=await transport.snapshot();verify(current);
    if(op.local_labels){
     const observed=localNames(current);
     if(same(observed,op.expected)){report.completed++;report.receipts.push({label:op.label,local:true,already_observed:true});notify();continue;}
     assert(same(observed,op.before),'Channel names changed after preview; recall stopped');
     assert(typeof transport.labels==='function','Local channel-name storage is unavailable');
     const stored=labelEngine().validate(await transport.labels(op.before,op.expected,current.device.serial),current.device.serial);
     report.receipts.push({label:op.label,local:true,persisted:true,revision:stored.revision});
     assert(same({channels:stored.channels,groups:stored.groups},op.expected),'Channel-name storage changed during recall; review current names');
     report.completed++;notify();continue;
    }
    if(op.rack_plan){try{const result=await rackEngine().execute(op.rack_plan,transport,{cancelled:()=>Date.now()>=deadline||options.cancelled?.(),onProgress:r=>options.onProgress?.({...clone(report),phase:`AFX rack: ${r.phase} ${r.completed}/${r.total}`})});report.receipts.push(...result.receipts);report.completed++;notify();continue;}catch(error){report.receipts.push(...(error.report?.receipts||[]));throw error;}}
    O.requireIntent(current,op.intent,C.metadata);
    // The panel stores brightness one step below the written value, so a value within 1 is already in place.
    const matches=v=>op.intent.type==='set_brightness'?Number.isInteger(v)&&Math.abs(v-op.expected)<=1:same(v,op.expected);
    const observed=project(at(current,op.path),op.expected);
    if(matches(observed)){report.completed++;report.receipts.push({label:op.label,already_observed:true});notify();continue;}
    const expectedBefore=op.intent.type==='set_pre_gain'&&modeGains.has(op.intent.channel)?modeGains.get(op.intent.channel):op.intent.type==='set_sample_rate'&&clockRateBefore!==undefined?clockRateBefore:op.before;
    assert(same(observed,expectedBefore),`${op.label}: changed after preview; recall stopped`);
    let receipt;
    try{receipt=await transport.control(op.intent,plan.device_epoch);}catch(error){
     if(!String(error).includes('already has this value'))throw error;
     const next=await transport.snapshot();ready(next,plan.device_epoch,canonical(plan.device));assert(matches(project(at(next,op.path),op.expected)),'No-op was not observed');receipt={already_observed:true};
    }
    if(!receipt.already_observed)assert(receipt.transmitted&&receipt.state_committed&&receipt.device_epoch===plan.device_epoch,'Unconfirmed session write');
    if(op.intent.type==='set_pre_type'&&!receipt.already_observed){
     const afterMode=await transport.snapshot();ready(afterMode,plan.device_epoch,canonical(plan.device));
     assert(same(at(afterMode,op.path),op.expected),'Input mode readback changed after confirmation');
     const channels=[op.intent.channel];if(afterMode.read_hydration.stereo_links.preamps?.[op.intent.channel>>1])channels.push(op.intent.channel^1);
     for(const ch of channels)modeGains.set(ch,afterMode.decoded_0x73.preamp_gains[ch]);
    }
    if(op.intent.type==='set_sync_source'&&!receipt.already_observed){
     const afterClock=await transport.snapshot();ready(afterClock,plan.device_epoch,canonical(plan.device));assert(afterClock.decoded_0x73?.sync_source===op.expected,'Clock source changed after confirmation');clockRateBefore=integer(afterClock.decoded_0x73?.base_index,0,6,'clock rate readback');
    }
    report.receipts.push({label:op.label,receipt});report.completed++;notify();
   }
   current=await transport.snapshot();verify(current);
   assert(prepare(plan.saved,current,plan.categories).operations.length===0,'Final selected settings differ; review partial recall');
   report.phase='complete';notify();return report;
  }catch(error){report.phase=options.cancelled?.()?'cancelled':'partial';report.error=String(error.message||error);notify();const failure=new Error(`Recall ${report.phase}: ${report.completed}/${report.total} confirmed. ${report.error}`);failure.report=report;throw failure;}
 }
 async function capture(transport,options={}){
  const start=await transport.snapshot();ready(start);const epoch=start.device_epoch,device=identity(start),deadline=Date.now()+MAX_MS;
  const pause=options.sleep||(ms=>new Promise(resolve=>setTimeout(resolve,ms)));
  if(transport.refresh&&options.refresh!==false){
   let pending=start;
   while((pending.read_refresh?.retry_after_ms||0)>0){assert(Date.now()<deadline&&!options.cancelled?.(),'Capture stopped');await pause(100);pending=await transport.snapshot();ready(pending,epoch,device);}
   const ticket=await transport.refresh(epoch);
   for(;;){assert(Date.now()<deadline&&!options.cancelled?.(),'Capture stopped');const value=await transport.snapshot();assert(value.connected&&value.device_epoch===epoch&&identity(value)===device,'Device changed during session capture');
    if(value.read_refresh?.request_id===ticket.request_id&&['ready','partial'].includes(value.read_refresh.phase)){ready(value,epoch,device);break;}await pause(100);
   }
  }
  await transport.readRack(epoch);let s=await transport.snapshot();ready(s,epoch,device);
  const loaded=new Map(Object.values(s.read_hydration.afx_strips).flat().filter(v=>v.type_id).map(v=>[`${v.type_id}#${v.inst}`,v]));
  const warnings={};let completed=0;const bankReads=new Set();
  for(const [key,slot]of loaded){assert(Date.now()<deadline&&!options.cancelled?.(),'Capture stopped');
   if(!C.metadata[slot.type_id]||([3,4].includes(slot.type_id)&&slot.inst>1))warnings['capture_'+key]='No verified parameter reader for this instance';
   else if(![3,4].includes(slot.type_id)||!bankReads.has(slot.type_id)){await transport.readParameters(slot.type_id,slot.inst,epoch);ready(await transport.snapshot(),epoch,device);bankReads.add(slot.type_id);}
   options.onProgress?.({phase:'capturing',completed:++completed,total:loaded.size});
  }
  s=await transport.snapshot();ready(s,epoch,device);const doc=D.capture(s,options.name||'Device setup');Object.assign(doc.read_errors,warnings);return D.validate(doc);
 }
 function toStock(doc){
  D.validate(doc);const d=doc.observed,components={},warnings=[];
  const put=(id,m)=>{assert(C.templates[id],`Missing stock component ${id}`);components[id]={...clone(C.templates[id]),cmp_session_memento:m};};
  if(d.mixers)for(const [bank,rows]of Object.entries(d.mixers)){assert(rows.length===33,'Incomplete mixer');put('com.antelope.components.modelled_mixer#$#'+bank,{memento_ver:1,data:{0:[clone(rows[0])],1:clone(rows.slice(1))}});}
  if(d.cyclic?.preamps)put('com.antelope.components.common.preamp',{memento_ver:1,data:d.cyclic.preamps.map((r,i)=>({...r,gain:d.cyclic.preamp_gains[i]}))});
  if(d.mic_emulations)put('com.antelope.components.common.mic_emu',{memento_ver:1,data:clone(d.mic_emulations)});
  const trims=[];
  if(d.cyclic?.monitor_trim!==undefined)trims.push({id:0,data:{control:1},channel_data:{level:[integer(d.cyclic.monitor_trim,0,6,'monitor trim level')]}});
  if(d.trim_configs)trims.push(...d.trim_configs.filter(r=>r.trim_id===1).map(r=>({id:1,data:{control:r.control},channel_data:{level:r.levels.map(v=>v.whole+v.fract/100)}})));
  if(d.trim_configs||trims.length)put('com.antelope.components.common.trim',trims);
  if(d.cyclic?.base_index!==undefined)put('com.antelope.components.common.sample_rate',{source:d.cyclic.sync_source,rate:d.cyclic.base_index});
  if(d.routing_banks){const matrix=[];for(const group of C.routing.destination_groups){const rows=d.routing_banks[group.wire_index];if(!rows){warnings.push(`${group.group_name}: unavailable`);continue;}const channels=group.channels.map((ch,i)=>{const value=rows[i],source=C.routing.source_groups[value.in_periph_id]?.channels[value.in_chann];assert(source,`Unknown routing source for ${ch.uniqueid}`);return {...ch,connected_to:source.uniqueid};});matrix.push({group_id:group.group_id,group_name:group.group_name,channels});}put('com.antelope.components.common.routing',{version:5,routing_matrix:matrix});}
  if(d.cyclic?.volumes?.length>=5)put('com.antelope.components.discrete4.monitor_headphones',d.cyclic.volumes.slice(0,5).map(r=>({volume:r.volume,mute:r.mute,dim:r.dim_on})));
  if(d.reverb_config){const gains={};for(const k of ['room_size','color','predelay','early_ref_gain','late_ref_delay','richness','reverb_time','reverb_level'])gains[k]=d.reverb_config[k];
   const m={TYPE:'AURAVERB',VERSION:3,gains,returns:{},returns_mutes:{},sends:{},pans:{}};
   (d.reverb_returns||[]).forEach((v,i)=>{m.returns[i]=v.level;m.returns_mutes[i]=v.mute;});
   for(let i=0;i<16;i++){const row=d.reverb_sends?.[i+1];if(row){m.sends[i]=row.level;m.pans[i]=row.pan;}}
   put('com.antelope.components.common.reverb',m);warnings.push('Stock Auraverb mementos omit reverb enable and send mute/solo; app JSON retains those fields');
  }
  const settings={},cy=d.cyclic||{};
  if(cy.monitor_trim!==undefined||d.panning_law!==undefined){
   if(cy.monitor_trim!==undefined&&d.panning_law!==undefined&&d.panning_law!==null)settings.SubSettingsTrimmers={monitor_trim:integer(cy.monitor_trim,0,6,'monitor trim level'),panning:integer(d.panning_law,0,3,'stock panning law')};
   else warnings.push('Stock Settings trimmers require observed monitor reference and panning law; incomplete subpanel omitted; app JSON retains available fields');
  }
  if(OSCILLATOR_FIELDS.some(k=>cy[k]!==undefined)){
   if(OSCILLATOR_FIELDS.every(k=>cy[k]!==undefined))settings.SubSettingsOscillators={freq_left:integer(cy.freq_left,0,1,'stock left oscillator frequency'),freq_right:integer(cy.freq_right,0,1,'stock right oscillator frequency'),level:integer(cy.level,0,3,'stock oscillator level'),mute_left:Number(bool(cy.mute_left,'stock left oscillator mute')),mute_right:Number(bool(cy.mute_right,'stock right oscillator mute'))};
   else warnings.push('Stock Settings oscillators require all five observed controls; incomplete subpanel omitted; app JSON retains available fields');
  }
  if(cy.volumes?.length>5){const row=cy.volumes[5];
   if(Number.isInteger(row?.volume)&&row.volume>=0&&row.volume<=96&&[0,1,true,false].includes(row?.mute)){
    settings.D4SettingsMisc={thunderbolt:null,line_out_volume:row.volume,line_out_mute:Number(bool(row.mute,'stock global Line Out mute'))};
    warnings.push('Stock Settings global Line Out uses the original USB profile with thunderbolt:null (latency not recorded). Enabled Thunderbolt stock settings reject that null before restoring global Line Out; review separately. App JSON retains the full observation.');
   }else warnings.push('Stock Settings global Line Out requires observed volume 0–96 and mute; incomplete or unsupported subpanel omitted; app JSON retains available fields');
  }
  if(cy.brightness!==undefined){
   if(Number.isInteger(cy.brightness)&&cy.brightness>=0&&cy.brightness<=100)settings.SubSettingsVisual={brightness:cy.brightness};
   else warnings.push('Observed display brightness is outside the stock slider range 0–100; stock Settings visual subpanel omitted without scaling; app JSON retains the raw value');
  }
  if(Object.keys(settings).length)put(STOCK_SETTINGS,settings);
  Object.assign(components,rackEngine().toStock(doc));
  let document=validateStock({session_version:'0.0.0',session_device_name:'Discrete4',session_device_slug:'discrete4',session_components:components});
  if(d.routing_banks||d.routing_labels)assert(!doc.read_errors.routing_labels,'Channel names are unavailable; retain the app observation before exporting a stock session');
  if(d.routing_labels)document=labelEngine().writeStock(document,d.routing_labels);
  else if(d.routing_banks)warnings.push('Channel names were not observed. Stock routing requires destination names, so this legacy export uses canonical destination names and may replace destination aliases. Unobserved source names are omitted.');
  return {document,warnings};
 }
 return {preparePreampMode,MAX_OPS,MAX_MS,CATEGORIES,DEFAULTS,parse,serialize,validate,validateStock,stockData,prepare,execute,capture,toStock,canonical,ready,clone,bounded};
});
