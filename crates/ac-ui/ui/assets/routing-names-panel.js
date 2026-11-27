/* Confirmed local routing aliases. Never changes a DTO or issues device commands. */
(function(){
 'use strict';
 const RL=window.RoutingLabels,copy=value=>JSON.parse(JSON.stringify(value)),get=id=>document.getElementById(id);
 const known=RL.catalog(),byId=new Map(known.channels.map(row=>[row.uniqueid,row])),groupNames=new Map(known.groups.map(row=>[row.group_id,row.name]));
 const client=RL.createClient({load:serial=>window.acDevice.loadRoutingLabels(serial),edit:(serial,changes)=>window.acDevice.editRoutingLabels(serial,changes)});
 let serial=null,generation=0,cache=null,flight=null,lastPoll=-Infinity,initialized=false,modal=0,needsPaint=false;
 const time=()=>{const value=window.performance?.now?.();return Number.isFinite(value)?value:Date.now();};
 const current=()=>{try{return RL.empty(window.__deviceSerial).device_serial;}catch(_){return null;}};
 const ready=()=>Boolean(window.acDevice?.isNative&&current()&&window.__sessionActivityReady===true&&!window.__closingSession&&!window.__sessionExitPending);
 function status(text){const node=get('routingNamesStatus');if(node)node.textContent=text;}
 function active(){return Boolean(cache&&serial===current());}
 function values(){return active()?copy({channels:cache.channels,groups:cache.groups}):{channels:{},groups:{}};}
 function library(){return active()?copy(cache):null;}
 function key(){return (current()||'unbound')+':'+(active()?cache.revision:'unavailable');}
 function channel(uid,fallback){return active()&&Object.hasOwn(cache.channels,uid)?cache.channels[uid]:typeof fallback==='string'?fallback:'';}
 function source(dto){
  const local=active()?cache:{channels:{}},seen=new Set(),epoch=window.state?.read_hydration_epoch;
  function visit(row,depth){
   const fallback=typeof row?.label==='string'?row.label:'Source unavailable';
   if(!row||typeof row!=='object'||depth>8||seen.has(row)||row.status!=='observed_get'||row.device_epoch!==epoch||!byId.has(row.source_uid))return {label:fallback,changed:false};
   seen.add(row);const own=Object.hasOwn(local.channels,row.source_uid),info=byId.get(row.source_uid),label=groupNames.get(info.group_id)+' '+(own?local.channels[row.source_uid]:info.name);
   if(!row.upstream)return {label:own?label:fallback,changed:own};
   const upstream=visit(row.upstream,depth+1);return own||upstream.changed?{label:label+' ← '+upstream.label,changed:true}:{label:fallback,changed:false};
  }
  return visit(dto,0).label;
 }
 function paint(){
  const button=get('routingNamesEdit');if(button)button.disabled=!ready();
  if(!needsPaint||window.__hardwareGestureActive||document.activeElement?.matches?.('input,select,textarea'))return;
  needsPaint=false;if(typeof window.renderAll==='function')window.renderAll();else window.refresh?.(true);
 }
 function bind(){
  const next=current();if(next===serial)return;
  serial=next;generation++;cache=null;flight=null;lastPoll=-Infinity;needsPaint=true;
  status(next?'Loading saved channel names…':'Channel names unavailable');paint();
 }
 function adopt(value,scope,token){
  if(serial!==scope||current()!==scope||generation!==token)throw Error('Interface changed while reading channel names');
  if(cache&&BigInt(value.revision)<BigInt(cache.revision))return copy(cache);
  if(cache&&value.revision===cache.revision&&window.SessionWorkflows.canonical(value)!==window.SessionWorkflows.canonical(cache))throw Error('Saved names changed without a new revision');
  if(!cache||cache.revision!==value.revision){cache=value;needsPaint=true;}
  status('Channel names saved on this computer');paint();return copy(cache);
 }
 async function read({force=false}={}){
  bind();paint();if(!ready())return library();
  if(flight)return flight;
  if(!force&&time()-lastPoll<1000)return library();lastPoll=time();
  const scope=serial,token=generation,pending=client.load(scope).then(value=>adopt(value,scope,token)).catch(error=>{
   if(serial===scope&&generation===token){generation++;cache=null;needsPaint=true;status('Saved channel names unavailable: '+error.message);paint();}
   throw error;
  }).finally(()=>{if(flight===pending)flight=null;});flight=pending;return pending;
 }
 function poll(){return read().catch(()=>null);}
 async function open(){
  const instance=++modal;
  try{
   await read({force:true});if(!ready()||!cache)throw Error('Current channel-name storage is unavailable');
   const scope=serial,token=generation;let baseline=copy(cache),selected=known.editable[0],shown='',edited=false,reset=false,saving=false;
   const valid=()=>instance===modal&&scope===current()&&scope===serial&&token===generation&&ready()&&Boolean(get('routingNameInput'));
   const message=text=>{if(instance===modal&&get('routingNameMessage'))get('routingNameMessage').textContent=text;};
   function show(){
    const info=RL.explain(baseline,selected),input=get('routingNameInput');shown=info.name;input.value=shown;edited=false;reset=false;
    for(const option of get('routingNameChannel').options)option.textContent=RL.explain(baseline,option.value).label;
    get('routingNameCanonical').textContent='Default: '+RL.explain({channels:{},groups:{}},selected).label;
    message(shown.length>RL.MAX_NAME_LENGTH?'This imported name is retained unless you edit or reset it.':'Names change only on this computer.');
   }
   async function save(){
    if(saving)return;
    try{
     if(!valid())throw Error('Interface or saved names changed; reopen the name editor');
     const desired=edited||reset?RL.interactive(baseline,selected,reset?null:get('routingNameInput').value):RL.normalize({channels:baseline.channels,groups:baseline.groups});
     if(!RL.changes(baseline,desired).length){show();message('No names changed.');return;}
     saving=true;get('routingNameInput').disabled=true;get('routingNameChannel').disabled=true;get('routingNameReset').disabled=true;get('routingNameReload').disabled=true;message('Saving channel name…');
     const result=await client.edit(baseline,desired);
     if(!valid())throw Error('Interface changed while saving the name; reopen the name editor');
     baseline=adopt(result,scope,token);show();message('Saved.');
     try{await window.SessionLifecycle?.refresh?.({fresh:true});}catch(error){message('Saved. Session status unavailable: '+error.message);}
    }catch(error){message('Name not updated: '+error.message);}
    finally{saving=false;if(instance===modal)for(const id of ['routingNameInput','routingNameChannel','routingNameReset','routingNameReload'])if(get(id))get(id).disabled=false;}
   }
   window.showModal({title:'Channel names',keepOpen:true,localOnly:true,body:'<p>Rename a physical or routing source. Audio routing and device settings stay the same.</p><label>Source <select id="routingNameChannel"></select></label><label>Name <input id="routingNameInput" type="text" maxlength="12"></label><p id="routingNameCanonical"></p><p><button class="mini" id="routingNameReset">Use default name</button> <button class="mini" id="routingNameReload">Reload saved names</button></p><p id="routingNameMessage" role="status"></p>',primary:'Save name',onPrimary:save,onMount:()=>{
    const select=get('routingNameChannel');for(const uid of known.editable){const option=document.createElement('option'),info=RL.explain(baseline,uid);option.value=uid;option.textContent=info.label;select.appendChild(option);}select.value=selected;
    select.onchange=()=>{selected=select.value;show();};get('routingNameInput').oninput=()=>{edited=true;reset=false;};
    get('routingNameReset').onclick=()=>{if(!valid())return;get('routingNameInput').value=byId.get(selected).name;edited=false;reset=true;message('Default name selected. Save to confirm.');};
    get('routingNameReload').onclick=async()=>{try{if(!valid())throw Error('Interface changed; reopen the editor');const latest=await read({force:true});if(!valid()||!latest)throw Error('Interface changed; reopen the editor');baseline=latest;show();}catch(error){message('Names could not be reloaded: '+error.message);}};show();
   }});return true;
  }catch(error){status('Channel names unavailable: '+error.message);return false;}
 }
 // Inline rename of one channel's name part (the group prefix is never stored). A blank name restores the default.
 async function rename(uid,name){
  await read({force:true});if(!ready()||!cache)throw Error('Current channel-name storage is unavailable');
  if(!known.editable.includes(uid))throw Error('This channel cannot be renamed');
  const scope=serial,token=generation,baseline=copy(cache),text=typeof name==='string'?name.trim():'';
  const desired=RL.interactive(baseline,uid,text?text:null);
  if(!RL.changes(baseline,desired).length)return false;
  const result=await client.edit(baseline,desired);
  adopt(result,scope,token);
  try{await window.SessionLifecycle?.refresh?.({fresh:true});}catch(_){}
  return true;
 }
 function initialize(){if(initialized)return;initialized=true;const button=get('routingNamesEdit');if(button)button.onclick=()=>open();poll();const timer=window.setInterval(poll,1000);window.addEventListener('pagehide',()=>window.clearInterval(timer),{once:true});}
 window.RoutingNames={initialize,poll,open,rename,channel,source,values,library,key};
 if(document.readyState==='loading')document.addEventListener('DOMContentLoaded',initialize,{once:true});else initialize();
})();
