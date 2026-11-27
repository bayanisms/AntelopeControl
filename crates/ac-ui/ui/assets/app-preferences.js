/* Local application preferences; independent of device state and sessions. */
(function(root,factory){const api=factory();if(typeof module==='object')module.exports=api;else root.AppPreferences=api.install(root);})(typeof window==='object'?window:globalThis,function(){
 'use strict';const KEY='antelope-control-preferences-v1',defaults=()=>({version:1,animations:true,confirmExit:true,showLog:false}),FIELDS=['animations','confirmExit','showLog'];
 function decode(raw){
  if(raw===null||raw===undefined)return defaults();
  if(typeof raw!=='string'||raw.length>512)throw Error('Invalid app preferences');
  const v=JSON.parse(raw);
  if(!v||Array.isArray(v)||v.version!==1||typeof v.animations!=='boolean'||(v.confirmExit!==undefined&&typeof v.confirmExit!=='boolean')||(v.showLog!==undefined&&typeof v.showLog!=='boolean')||Object.keys(v).some(k=>!['version',...FIELDS].includes(k)))throw Error('Invalid app preferences');
  return {version:1,animations:v.animations,confirmExit:v.confirmExit===undefined?true:v.confirmExit,showLog:v.showLog===true};
 }
 function encode(value){return JSON.stringify(decode(JSON.stringify(value)));}
 function install(win){
  let current=defaults(),transient={};
  const storage=()=>win.localStorage;
  function apply(){const root=win.document.documentElement;root.setAttribute('data-animations',current.animations?'on':'off');root.setAttribute('data-show-log',current.showLog?'on':'off');const box=win.document.getElementById?.('settingsShowLog');if(box)box.checked=current.showLog;}
  function read(){
   let raw;try{const store=storage();if(!store){apply();return {...current};}raw=store.getItem(KEY);}catch(_){apply();return {...current};}
   let stored;try{stored=decode(raw);}catch(_){stored=defaults();}
   current={...stored,...transient};apply();return {...current};
  }
  function save(value){
   if(!value||typeof value!=='object'||Array.isArray(value)||Object.keys(value).some(k=>!['version',...FIELDS].includes(k))||(value.version!==undefined&&value.version!==1))throw Error('Invalid app preferences');
   for(const key of FIELDS)if(Object.hasOwn(value,key)&&typeof value[key]!=='boolean')throw Error('Invalid app preferences');
   let base=current;try{const raw=storage()?.getItem(KEY);if(raw!==null&&raw!==undefined)base=decode(raw);}catch(_){}
   const next=decode(encode({...base,...transient,...value,version:1}));let persisted=false;
   try{const store=storage();if(store){store.setItem(KEY,encode(next));persisted=true;}}catch(_){}
   if(persisted)transient={};else for(const key of FIELDS)if(Object.hasOwn(value,key))transient[key]=next[key];
   current=next;apply();return {value:{...current},persisted};
  }
  const CHECKS=[['animations','appAnimations'],['confirmExit','appConfirmExit'],['showLog','appShowLog']];
  function open(){
   let shown=read();
   win.showModal({title:'Display',primary:'Save',keepOpen:true,localOnly:true,
    body:'<div class="modal-row"><label for="appAnimations">Transition animations</label><input id="appAnimations" type="checkbox"></div><div class="modal-row"><label for="appConfirmExit">Ask before quitting with unsaved changes</label><input id="appConfirmExit" type="checkbox"></div><div class="modal-row"><label for="appShowLog">Show event log</label><input id="appShowLog" type="checkbox"></div><p>Applies to this app. macOS Reduce Motion is respected.</p><p id="appPreferencesMessage" role="status" aria-live="polite"></p>',
    onMount:()=>{for(const [key,id]of CHECKS)win.document.getElementById(id).checked=shown[key];},
    onPrimary:()=>{const patch={version:1};for(const [key,id]of CHECKS)if(win.document.getElementById(id).checked!==shown[key])patch[key]=win.document.getElementById(id).checked;const result=save(patch);shown=result.value;for(const [key,id]of CHECKS)win.document.getElementById(id).checked=shown[key];win.document.getElementById('appPreferencesMessage').textContent=result.persisted?'Saved.':'Applied for this window. These preferences could not be saved.';return result;}});
  }
  const changed=event=>{if(event.key===KEY||event.key===null)read();};
  win.addEventListener?.('storage',changed);read();
  return Object.freeze({read,save,open,current:()=>({...current}),dispose:()=>win.removeEventListener?.('storage',changed)});
 }
 return Object.freeze({KEY,defaults,decode,encode,install});
});
