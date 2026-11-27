/* Local routing names. No device state assignment, requests or hardware writes. */
(function(root,factory){
 const api=factory(typeof module==='object'?require('./session-catalog.js'):root.SessionCatalog,typeof module==='object'?require('./session-workflows.js'):root.SessionWorkflows);
 if(typeof module==='object')module.exports=api;else root.RoutingLabels=api;
})(typeof window==='object'?window:globalThis,function(C,W){
 'use strict';
 const MAX_NAME_LENGTH=12,MAX_TEXT_UNITS=4096,MAX_BYTES=262144,ROUTING='com.antelope.components.common.routing';
 const assert=(value,message)=>{if(!value)throw Error(message);},copy=W.clone,same=(a,b)=>W.canonical(a)===W.canonical(b),plain=value=>value!==null&&typeof value==='object'&&!Array.isArray(value);
 const size=value=>new TextEncoder().encode(JSON.stringify(value)).length,channels=new Map(),groups=new Map();
 let editable=true;
 for(const [direction,list]of [['source',C.routing.source_groups],['destination',C.routing.destination_groups]])for(const group of list){
  if(direction==='source'&&group.group_id==='MUTE0')editable=false;
  assert(!groups.has(group.group_id),'Duplicate canonical routing group');
  const row={group_id:group.group_id,name:group.group_name,direction,wire_index:group.wire_index??list.indexOf(group),channels:[]};
  groups.set(group.group_id,row);
  for(const [index,channel]of group.channels.entries()){
   assert(!channels.has(channel.uniqueid),'Duplicate canonical routing channel');
   const info={uniqueid:channel.uniqueid,name:channel.name,group_id:group.group_id,direction,index,editable:direction==='source'&&editable};
   channels.set(channel.uniqueid,info);row.channels.push(channel.uniqueid);
  }
 }
 function serial(value){assert(typeof value==='string'&&/^[A-Za-z0-9_-]{1,80}$/.test(value)&&value!=='unknown','A known interface serial is required');return value;}
 function revision(value){assert(typeof value==='string'&&/^(0|[1-9][0-9]{0,19})$/.test(value)&&BigInt(value)<=18446744073709551615n,'An exact routing-name revision is required');return value;}
 function exact(value,list,label){assert(plain(value)&&Object.keys(value).length===list.length&&Object.keys(value).every(key=>list.includes(key)),`Invalid ${label} fields`);}
 function text(value){
  assert(typeof value==='string'&&value.length<=MAX_TEXT_UNITS&&!value.includes('\0'),'Invalid saved routing name');
  for(let i=0;i<value.length;i++){const unit=value.charCodeAt(i);if(unit>=0xd800&&unit<=0xdbff){const next=value.charCodeAt(++i);assert(next>=0xdc00&&next<=0xdfff,'Invalid Unicode routing name');}else assert(unit<0xdc00||unit>0xdfff,'Invalid Unicode routing name');}
  return value;
 }
 function validateValues(value){
  exact(value,['channels','groups'],'routing-name values');
  for(const [kind,known]of [['channels',channels],['groups',groups]]){
   assert(plain(value[kind]),'Invalid saved routing names');
   for(const [id,name]of Object.entries(value[kind])){assert(known.has(id),'Unknown saved routing-name identity');text(name);}
  }
  assert(size(value)<=MAX_BYTES,'Routing names exceed 256 KiB');return copy(value);
 }
 function normalize(value){const result=validateValues(value);for(const [kind,known]of [['channels',channels],['groups',groups]])for(const [id,name]of Object.entries(result[kind]))if(name===known.get(id).name)delete result[kind][id];return result;}
 function empty(deviceSerial){return {version:1,device_serial:serial(deviceSerial),revision:'0',channels:{},groups:{}};}
 function validate(value,deviceSerial=value?.device_serial){
  serial(deviceSerial);exact(value,['version','device_serial','revision','channels','groups'],'routing-name library');
  assert(value.version===1&&value.device_serial===deviceSerial,'Routing names belong to a different interface');revision(value.revision);
  const values=validateValues({channels:value.channels,groups:value.groups});assert(same(values,normalize(values)),'Saved routing names must contain overrides only');
  assert(value.revision!=='0'||Object.keys(values.channels).length+Object.keys(values.groups).length===0,'Invalid zero-revision routing names');assert(size(value)<=MAX_BYTES,'Routing-name library exceeds 256 KiB');return copy(value);
 }
 function values(value){if(value===undefined||value===null)return {channels:{},groups:{}};return normalize({channels:Object.hasOwn(value,'channels')?value.channels:{},groups:Object.hasOwn(value,'groups')?value.groups:{}});}
 function expanded(value){const local=values(value);return {channels:Object.fromEntries([...channels].map(([id,row])=>[id,Object.hasOwn(local.channels,id)?local.channels[id]:row.name])),groups:Object.fromEntries([...groups].map(([id,row])=>[id,Object.hasOwn(local.groups,id)?local.groups[id]:row.name]))};}
 function catalog(){return {channels:[...channels.values()].map(copy),groups:[...groups.values()].map(copy),editable:[...channels.values()].filter(row=>row.editable).map(row=>row.uniqueid)};}
 function explain(value,id){
  const local=values(value),row=channels.get(id);assert(row,'Unknown routing channel');const group=groups.get(row.group_id),name=Object.hasOwn(local.channels,id)?local.channels[id]:row.name;
  return {...copy(row),canonical:row.name,name,group_name:group.name,saved_group_name:Object.hasOwn(local.groups,row.group_id)?local.groups[row.group_id]:group.name,label:`${group.name} ${name}`,overridden:Object.hasOwn(local.channels,id)};
 }
 function interactive(value,id,name){
  const result=values(value),row=channels.get(id);assert(row?.editable,'This routing channel has no stock table rename action');
  if(name===null){delete result.channels[id];return result;}
  text(name);assert(name.length<=MAX_NAME_LENGTH,'Routing names are limited to 12 characters');
  if(!name.trim())return result;
  if(name===row.name)delete result.channels[id];else result.channels[id]=name;return result;
 }
 function changes(before,after){
  const a=values(before),b=values(after),result=[];
  for(const [kind,prefix]of [['channels','channel:'],['groups','group:']])for(const id of [...new Set([...Object.keys(a[kind]),...Object.keys(b[kind])])].sort()){
   const expected=Object.hasOwn(a[kind],id)?a[kind][id]:null,value=Object.hasOwn(b[kind],id)?b[kind][id]:null;
   if(expected!==value)result.push({field:prefix+id,expected,value});
  }
  return result;
 }
 function routingPart(document){
  assert(plain(document),'A routing memento or stock session is required');
  if(Array.isArray(document.routing_matrix))return document;
  assert(plain(document.session_components),'A routing memento or stock session is required');
  const component=document.session_components[ROUTING];return component?component.cmp_session_memento:null;
 }
 function extractStock(document,baseValues={channels:{},groups:{}}){
  W.bounded(document);
  const part=routingPart(document);if(part===null)return null;
  assert(plain(part)&&part.version===5&&Array.isArray(part.routing_matrix),'Unsupported stock routing names');
  const result=values(baseValues),seenGroups=new Set(),seenChannels=new Set();
  for(const group of part.routing_matrix){
   assert(plain(group)&&typeof group.group_id==='string'&&Array.isArray(group.channels),'Invalid stock routing group');
   assert(!seenGroups.has(group.group_id),'Duplicate stock routing group');seenGroups.add(group.group_id);
   const knownGroup=groups.get(group.group_id);
   if(knownGroup){text(group.group_name);if(group.group_name===knownGroup.name)delete result.groups[group.group_id];else result.groups[group.group_id]=group.group_name;}
   for(const channel of group.channels){
    assert(plain(channel)&&typeof channel.uniqueid==='string','Invalid stock routing channel');assert(!seenChannels.has(channel.uniqueid),'Duplicate stock routing channel');seenChannels.add(channel.uniqueid);
    const known=channels.get(channel.uniqueid);if(!known)continue;
    assert(known.group_id===group.group_id,'Stock routing name belongs to a different group');text(channel.name);
    if(channel.name===known.name)delete result.channels[channel.uniqueid];else result.channels[channel.uniqueid]=channel.name;
   }
  }
  return validateValues(result);
 }
 function writeStock(document,localValues){
  W.bounded(document);
  const result=copy(document),local=values(localValues);let part=routingPart(result);
  if(part===null){assert(C.templates[ROUTING],'Stock routing component is unavailable');result.session_components[ROUTING]={...copy(C.templates[ROUTING]),cmp_session_memento:{version:5,routing_matrix:[]}};part=result.session_components[ROUTING].cmp_session_memento;}
  extractStock(part);const seenGroups=new Set(),seenChannels=new Set();
  for(const group of part.routing_matrix){
   const known=groups.get(group.group_id);if(!known)continue;seenGroups.add(group.group_id);
   group.group_name=Object.hasOwn(local.groups,group.group_id)?local.groups[group.group_id]:known.name;
   for(const channel of group.channels){const info=channels.get(channel.uniqueid);if(!info)continue;seenChannels.add(channel.uniqueid);channel.name=Object.hasOwn(local.channels,channel.uniqueid)?local.channels[channel.uniqueid]:info.name;}
  }
  // Source names are local model state; source connected_to stays null. Never
  // construct an unobserved destination connection just to serialize a name.
  for(const group of groups.values()){
   let target=part.routing_matrix.find(row=>row.group_id===group.group_id);
   if(group.direction==='source'){
    if(!target){target={group_id:group.group_id,group_name:Object.hasOwn(local.groups,group.group_id)?local.groups[group.group_id]:group.name,channels:[]};part.routing_matrix.push(target);}
    for(const id of group.channels)if(!seenChannels.has(id))target.channels.push({name:Object.hasOwn(local.channels,id)?local.channels[id]:channels.get(id).name,uniqueid:id,connected_to:null});
   }else if(!target&&Object.hasOwn(local.groups,group.group_id))part.routing_matrix.push({group_id:group.group_id,group_name:local.groups[group.group_id],channels:[]});
  }
  for(const id of Object.keys(local.channels))if(channels.get(id).direction==='destination'&&!seenChannels.has(id))throw Error(`Cannot export the local name for ${id}: destination routing was not observed`);
  W.bounded(result);return result;
 }
 function createClient(transport,{timeoutMs=5000}={}){
  const request=(method,args)=>{assert(typeof transport?.[method]==='function','Native routing-name storage is unavailable');return new Promise((resolve,reject)=>{const timer=setTimeout(()=>reject(Error('Routing-name storage timed out; no device settings were applied')),timeoutMs);Promise.resolve().then(()=>transport[method](...args)).then(value=>{clearTimeout(timer);resolve(value);},error=>{clearTimeout(timer);reject(error);});});};
  return {
   async load(deviceSerial){serial(deviceSerial);return validate(await request('load',[deviceSerial]),deviceSerial);},
   async edit(before,desiredValues){
    const previous=validate(before),desired=values(desiredValues),patch=changes(previous,desired),deviceSerial=previous.device_serial;
    const result=validate(await request('edit',[deviceSerial,copy(patch)]),deviceSerial);
    assert(BigInt(result.revision)>=BigInt(previous.revision)&&(!patch.length||BigInt(result.revision)>BigInt(previous.revision)),'Routing-name edit was not confirmed');
    for(const item of patch){const kind=item.field.startsWith('channel:')?'channels':'groups',id=item.field.slice(item.field.indexOf(':')+1),actual=Object.hasOwn(result[kind],id)?result[kind][id]:null;assert(actual===item.value,'Routing-name edit was not confirmed');}
    return result;
   }
  };
 }
 return {MAX_NAME_LENGTH,MAX_TEXT_UNITS,MAX_BYTES,catalog,empty,validate,validateValues,normalize,expanded,explain,interactive,changes,extractStock,writeStock,createClient};
});
