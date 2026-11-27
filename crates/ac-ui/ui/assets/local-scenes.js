/* Device-scoped local files, legacy migration and field-level conflict checks. */
(function(root,factory){
 const api=factory(typeof module==='object'?require('./session-workflows.js'):root.SessionWorkflows,typeof module==='object'?require('./session-document.js'):root.SessionDocument,typeof module==='object'?require('./afx-presets.js'):root.AfxPresets,typeof module==='object'?require('./afx-links.js'):root.AfxLinks);
 if(typeof module==='object')module.exports=api;else root.LocalScenes=api;
})(typeof window==='object'?window:globalThis,function(W,D,A,L){
 'use strict';
 const require=(v,m)=>{if(!v)throw Error(m);},copy=W.clone,same=(a,b)=>W.canonical(a)===W.canonical(b);
 function validate(value,serial,{legacy=false}={}){
  require(value&&typeof value==='object'&&!Array.isArray(value)&&value.version===1&&Array.isArray(value.slots)&&value.slots.length===8,'Invalid local scenes');
  require(typeof serial==='string'&&/^[a-zA-Z0-9_-]{1,80}$/.test(serial)&&serial!=='unknown','A known device is required for local scenes');
  require(Object.keys(value).every(k=>['version','slots','undo','afxUndo','afxLinkUndo',...(!legacy?['device_serial','revision']:[])].includes(k)),'Unknown local scene field');
  if(!legacy)require(value.device_serial===serial&&typeof value.revision==='string'&&/^(0|[1-9][0-9]{0,19})$/.test(value.revision)&&BigInt(value.revision)<=18446744073709551615n,'Invalid local scene identity or revision');
  for(const key of ['undo','afxUndo','afxLinkUndo'])require(value[key]===null||(legacy&&value[key]===undefined)||(value[key]&&typeof value[key]==='object'&&!Array.isArray(value[key])),'Invalid local recovery entry');
  const observed=doc=>{D.validate(doc);require(doc.source.device.serial===serial,'Recovery belongs to a different device');};
  for(const slot of value.slots){if(slot===null)continue;require(slot&&Object.keys(slot).length===3&&Object.keys(slot).every(k=>['name','saved_at','document'].includes(k))&&typeof slot.name==='string'&&slot.name.length<=120&&typeof slot.saved_at==='string'&&new Date(slot.saved_at).toISOString()===slot.saved_at,'Invalid local scene entry');W.validate(slot.document);if(slot.document.format)require(slot.document.source.device.serial===serial,'Scene belongs to a different device');}
  if(value.undo){observed(value.undo.document);require(Array.isArray(value.undo.categories)&&value.undo.categories.length>0&&new Set(value.undo.categories).size===value.undo.categories.length&&value.undo.categories.every(k=>Object.hasOwn(W.CATEGORIES,k)),'Invalid recovery categories');}
  if(value.afxUndo){require(Number.isInteger(value.afxUndo.strip)&&value.afxUndo.strip>=0&&value.afxUndo.strip<36,'Invalid AFX recovery strip');A.decode(value.afxUndo.document);}
  if(value.afxLinkUndo){L.validateRecovery(value.afxLinkUndo);require(value.afxLinkUndo.device.serial===serial,'AFX recovery belongs to another device');}
  require(new TextEncoder().encode(JSON.stringify(value)).length<=2200000,'Local scene storage is full; export a session file');
  return copy({...value,undo:value.undo||null,afxUndo:value.afxUndo||null,afxLinkUndo:value.afxLinkUndo||null});
 }
 function field(doc,key){return key.startsWith('slot:')?doc.slots[Number(key.slice(5))]:doc[key];}
 function changes(before,after){
  const result=[];
  for(const key of [...Array.from({length:8},(_,i)=>`slot:${i}`),'undo','afxUndo','afxLinkUndo'])if(!same(field(before,key),field(after,key)))result.push({field:key,expected:copy(field(before,key)),value:copy(field(after,key))});
  return result;
 }
 function create(transport,legacyStorage,{timeoutMs=5000}={}){
  const request=action=>new Promise((resolve,reject)=>{const timer=setTimeout(()=>reject(Error('Local scene storage timed out; the save may still finish, so reopen Scenes to check what was stored')),timeoutMs);Promise.resolve().then(action).then(value=>{clearTimeout(timer);resolve(value);},error=>{clearTimeout(timer);reject(error);});});
  return {
   async read(serial){
    require(typeof serial==='string'&&/^[a-zA-Z0-9_-]{1,80}$/.test(serial)&&serial!=='unknown','A known device is required for local scenes');
    require(typeof transport.load==='function','Native local scene storage is unavailable');
    let doc=validate(await request(()=>transport.load(serial)),serial);
    if(doc.revision==='0'){
     const storage=legacyStorage?.(),raw=storage?.getItem('ac-local-scenes-v1-'+serial);
     if(raw){require(raw.length<=2200000,'Legacy local scene storage exceeds its limit');const legacy=validate(JSON.parse(raw),serial,{legacy:true});doc=validate(await request(()=>transport.migrate(serial,legacy)),serial);}
    }
    return doc;
   },
   async save(before,after,requiredFields=[]){
    const serial=before.device_serial;validate(before,serial);validate(after,serial);
    const patch=changes(before,after);
    for(const key of requiredFields){require(/^(slot:[0-7]|undo|afxUndo|afxLinkUndo)$/.test(key),'Invalid local scene target');if(!patch.some(c=>c.field===key))patch.push({field:key,expected:copy(field(before,key)),value:copy(field(after,key))});}
    if(!patch.length){const current=await this.read(serial);require(same(current,before),'Local scenes changed in another window; review before saving');return current;}
    require(typeof transport.edit==='function','Native local scene storage is unavailable');
    const result=validate(await request(()=>transport.edit(serial,patch)),serial);
    require(BigInt(result.revision)>BigInt(before.revision)&&patch.every(c=>same(field(result,c.field),c.value)),'Local scene save was not confirmed');
    return result;
   }
  };
 }
 return {validate,changes,create};
});
