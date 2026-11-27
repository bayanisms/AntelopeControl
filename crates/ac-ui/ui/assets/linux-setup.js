/* Linux first-launch setup: install the AppImage, add the device access rule, find the interface.
   Talks only to the linux_setup_* commands; never writes to the interface. */
(function(win){
 'use strict';
 const doc=win.document,SKIP_KEY='antelope-control-linux-setup-skip-install-v1';
 let overlay=null,status=null,busy='',errors={},note='';
 const invoke=(name)=>{const call=win.__TAURI__?.core?.invoke;return call?call(name):Promise.reject(Error('Setup is only available inside the app.'));};
 const esc=(value)=>String(value??'').replace(/[&<>"']/g,(c)=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
 function skipInstall(){try{return win.localStorage?.getItem(SKIP_KEY)==='1';}catch(_){return false;}}
 function setSkipInstall(on){try{if(on)win.localStorage?.setItem(SKIP_KEY,'1');else win.localStorage?.removeItem(SKIP_KEY);}catch(_){}}
 const installOpen=(s)=>s.install==='missing'||s.install==='update';
 /* The rule only matters when the interface is not already usable (some systems grant access another way). */
 const ruleOpen=(s)=>s.rule!=='current'&&s.device!=='usable';
 function needsAttention(s){
  if(!s||!s.applicable)return false;
  return (installOpen(s)&&!skipInstall())||ruleOpen(s)||s.device==='no_access'||s.device==='no_hidraw';
 }
 function stepState(key,s){
  if(busy===key)return 'busy';
  if(errors[key])return 'error';
  if(key==='install')return s.install==='installed'?'done':s.install==='not_applicable'?'skip':'todo';
  if(key==='rule')return s.rule==='current'?'done':s.device==='usable'?'skip':'todo';
  return s.device==='usable'?'done':s.device==='not_attached'?'wait':'todo';
 }
 const MARK={done:'✓',todo:'•',wait:'…',busy:'…',error:'!',skip:'–'};
 function installStep(s){
  const state=stepState('install',s);let text,action='';
  if(s.install==='installed')text=`Installed at <code>${esc(s.install_path)}</code>. Start it from your applications menu.`;
  else if(s.install==='not_applicable')text='This copy was not started from an AppImage, so there is nothing to install.';
  else{
   text=s.install==='update'?`An older copy is installed at <code>${esc(s.install_path)}</code>. Replace it with this one.`:`Copies this AppImage to <code>${esc(s.install_path)}</code> and adds AntelopeControl to your applications menu. No password needed.`;
   action=`<button class="mini ls-act" data-ls="install"${busy?' disabled':''}>${busy==='install'?'Installing…':s.install==='update'?'Update':'Install'}</button>`;
  }
  return step('install',state,'Install the app',text,action);
 }
 function ruleStep(s){
  const state=stepState('rule',s);let text,action='';
  if(s.rule==='current')text=`The access rule is in place at <code>${esc(s.rule_path)}</code>.`;
  else if(s.device==='usable')text='Your account can already reach the interface, so no rule is needed.';
  else{
   text=`Linux only lets administrators talk to the interface until a rule grants your account access. This writes <code>${esc(s.rule_path)}</code>${s.rule==='outdated'?' (replacing an older version)':''} and asks for your password.`;
   if(s.pkexec)action=`<button class="mini ls-act" data-ls="rule"${busy?' disabled':''}>${busy==='rule'?'Waiting for password…':'Allow access'}</button>`;
   else text+=' No graphical password prompt (pkexec) was found, so run the command below in a terminal, then press Check again.';
  }
  const manual=s.manual_rule_command&&state!=='done'&&state!=='skip'&&(!s.pkexec||errors.rule);
  const extra=manual?`<div class="ls-manual"><span>${s.pkexec?'Or run this in a terminal:':'Command:'}</span><pre id="lsManual">${esc(s.manual_rule_command)}</pre><button class="mini" data-ls="copy">Copy</button></div>`:'';
  return step('rule',state,'Allow access to the interface',text,action,extra);
 }
 function deviceStep(s){
  const state=stepState('device',s);let text,extra='';
  if(s.device==='usable')text=`Found ${esc(s.device_name||'the interface')}${s.device_node?` at <code>${esc(s.device_node)}</code>`:''}. Ready to use.`;
  else if(s.device==='no_access')text=`Found ${esc(s.device_name||'the interface')}, but your account cannot open it yet. ${s.rule==='current'?'Unplug the USB cable and plug it back in so the rule takes effect, then press Check again.':'Finish the step above.'}`;
  else if(s.device==='no_hidraw')text=`Found ${esc(s.device_name||'the interface')} on USB, but the system has not created its control device. Unplug it, plug it back in and press Check again.`;
  else{
   text='No interface found on USB.';
   extra='<ul class="ls-tips"><li>Switch the interface on and wait until it has finished starting.</li><li>Use a data USB cable in the interface\'s USB port. Thunderbolt is not supported.</li><li>Try another port on the computer, without a hub.</li><li>In a terminal, <code>lsusb -d 23e5:</code> should list it.</li></ul>';
  }
  return step('device',state,'Find the interface',text,'',extra);
 }
 function step(key,state,title,text,action,extra){
  const error=errors[key]?`<p class="ls-error" role="alert">${esc(errors[key])}</p>`:'';
  return `<li class="ls-step" data-state="${state}"><span class="ls-mark" aria-hidden="true">${MARK[state]}</span><div class="ls-main"><div class="ls-head"><h4>${title}</h4>${action||''}</div><p>${text}</p>${error}${extra||''}</div></li>`;
 }
 function cabinetStep(s){
  return step('cabinet',s.cabinet_data?'done':'skip','Cabinet models (optional)',
   s.cabinet_data?'Model data is ready.':'Download directly from Antelope (327 MiB), or import an existing data file. The factory app does not need to run. You can skip this and use all other controls.',
   '<button class="mini ls-act" data-ls="cabinet">'+(s.cabinet_data?'Model data…':'Download or import…')+'</button>');
 }
 function paint(){
  if(!overlay||!status)return;
  const s=status,ready=s.device==='usable'&&!ruleOpen(s),pending=installOpen(s);
  const summary=ready?(pending?'The interface is ready. Installing the app is optional but recommended.':'Everything is set up.'):'A few things are needed before AntelopeControl can talk to your interface.';
  overlay.querySelector('.modal-body').innerHTML=`<p class="ls-summary">${summary}</p><ol class="ls-steps">${installStep(s)}${ruleStep(s)}${deviceStep(s)}${cabinetStep(s)}</ol>${note?`<p class="ls-note" role="status">${esc(note)}</p>`:''}`;
  const skipBox=pending?`<label class="ls-skip"><input type="checkbox" id="lsSkip"${skipInstall()?' checked':''}> Don't ask me to install again</label>`:'<span></span>';
  overlay.querySelector('.modal-actions').innerHTML=`${skipBox}<span class="ls-buttons"><button data-ls="check"${busy?' disabled':''}>${busy==='check'?'Checking…':'Check again'}</button><button class="primary" data-ls="close">${ready?'Done':'Not now'}</button></span>`;
 }
 async function run(key,command){
  if(busy)return;
  busy=key;delete errors[key];note='';paint();
  const before=status;
  try{status=await invoke(command);}catch(error){errors[key]=String(error?.message||error);}
  busy='';
  if(key==='install'&&!errors.install&&status.install==='installed')note='Installed. From now on start AntelopeControl from your applications menu; the downloaded file is no longer needed.';
  if(status.device==='usable'&&before?.device!=='usable')reconnect();
  paint();
 }
 function reconnect(){try{win.acDevice?.retryDaemonConnection?.()?.catch?.(()=>{});}catch(_){}}
 function onClick(event){
  const target=event.target.closest?.('[data-ls]');if(!target||target.disabled)return;
  const what=target.getAttribute('data-ls');
  if(what==='install')run('install','linux_setup_install_app');
  else if(what==='rule')run('rule','linux_setup_install_rule');
  else if(what==='check')run('check','linux_setup_status');
  else if(what==='cabinet'){close();win.CabinetSetup.open().catch(error=>win.log?.(String(error)));}
  else if(what==='close')close();
  else if(what==='copy'){
   const text=doc.getElementById('lsManual')?.textContent||'';
   Promise.resolve().then(()=>win.navigator.clipboard.writeText(text)).then(()=>{target.textContent='Copied';},()=>{const range=doc.createRange();range.selectNodeContents(doc.getElementById('lsManual'));const sel=win.getSelection();sel.removeAllRanges();sel.addRange(range);target.textContent='Selected — press Ctrl+C';});
  }
 }
 function show(){
  if(!overlay){
   overlay=doc.createElement('div');overlay.className='modal-backdrop ls-backdrop';overlay.setAttribute('data-local-only','');
   overlay.innerHTML='<div class="modal ls-modal" role="dialog" aria-modal="true" aria-labelledby="lsTitle"><div class="modal-hdr"><h3 id="lsTitle">Set up AntelopeControl</h3><button class="modal-close" data-ls="close" aria-label="Close setup">×</button></div><div class="modal-body"></div><div class="modal-actions ls-actions"></div></div>';
   overlay.addEventListener('click',onClick);
   overlay.addEventListener('change',(event)=>{if(event.target.id==='lsSkip')setSkipInstall(event.target.checked);});
   overlay.addEventListener('keydown',(event)=>{if(event.key==='Escape')close();});
   doc.body.appendChild(overlay);
  }
  paint();overlay.querySelector('[data-ls="close"].primary')?.focus();
 }
 function close(){if(overlay){overlay.remove();overlay=null;}errors={};note='';}
 function render(next){status=next;errors={};note='';busy='';show();}
 async function open(){status=await invoke('linux_setup_status');errors={};note='';if(status.applicable)show();return status;}
 function revealSettingsRow(){const row=doc.getElementById('linuxSetupRow');if(row)row.hidden=false;}
 async function start(){
  let first;try{first=await invoke('linux_setup_status');}catch(_){return;}
  if(!first||!first.applicable)return;
  revealSettingsRow();
  if(needsAttention(first)){status=first;show();}
 }
 win.LinuxSetup={open,render,close,needsAttention};
 if(doc.readyState==='loading')doc.addEventListener('DOMContentLoaded',start);else start();
})(window);
