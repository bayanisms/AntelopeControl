/* Passive processor meters and local clip acknowledgement. No device calls. */
(function(root,factory){
  if(typeof module==='object'&&module.exports)module.exports=factory(require('./afx-meters.js'));
  else root.AfxMeterPanel=factory(root.AfxMeters);
})(typeof globalThis!=='undefined'?globalThis:this,function(M){
  'use strict';
  function createPanel(options={}){
    const tracker=M.createTracker(),clock=options.clock||M.monotonicNow,schedule=options.schedule||setTimeout,cancel=options.cancel||clearTimeout;
    let timer=null,version=0;
    function update(state,observation,onExpire){
      const token=++version;
      if(timer!==null){cancel(timer);timer=null;}
      tracker.ingest(observation,state.read_hydration_epoch,state.afx_channels,clock());
      function checkExpiry(){
        if(token!==version)return;
        timer=null;
        const remaining=tracker.remaining(clock());
        if(remaining>0)timer=schedule(checkExpiry,remaining+1);
        else onExpire?.();
      }
      const delay=tracker.remaining(clock());
      if(delay>0)timer=schedule(checkExpiry,delay+1);
    }
    function draw(state,document,channel,slot,holder){
      const reading=tracker.reading(channel,slot,state.afx_channels,clock());
      const names=reading?Object.keys(reading.meters).filter(name=>reading.meters[name].level!==null):[];
      const layout=reading?JSON.stringify([reading.context,names,reading.bypassed]):'unavailable';
      // The rack itself is cached. Preserve these nodes during cyclic samples,
      // including keyboard focus on the local clip acknowledgement button.
      if(holder.dataset.meterLayout!==layout){
        holder.replaceChildren();holder.dataset.meterLayout=layout;
        holder.className='afx-live-meters'+(reading?'':' unavailable');
        holder.dataset.meterContext=reading?.context||'';
        holder._afxMeterNodes={};holder._afxClip=null;
        if(!reading){holder.textContent='Meter data unavailable';return;}
        for(const name of names){
          const label=document.createElement('label');label.textContent={peakmeter:'Level',gain_reduction:'Reduction',exp_meter:'Expander'}[name]||'Meter';
          const meter=document.createElement('meter');meter.min=0;meter.max=1;
          meter.setAttribute('aria-label',`${label.textContent}${reading.bypassed?' · bypassed':''}`);
          label.appendChild(meter);holder.appendChild(label);holder._afxMeterNodes[name]=meter;
        }
        const clip=document.createElement('button');clip.textContent='CLIP';
        clip.setAttribute('data-local-only','');
        clip.setAttribute('aria-label','Clear processor clip indicator');
        clip.onclick=()=>{if(tracker.reset(channel,slot,state.afx_channels,reading.context,clock())){
          clip.disabled=true;clip.className='afx-meter-clip';clip.setAttribute('aria-pressed','false');
        }};
        holder.appendChild(clip);holder._afxClip=clip;
      }
      if(!reading)return;
      for(const name of names)holder._afxMeterNodes[name].value=reading.bypassed?0:reading.meters[name].level;
      const clip=holder._afxClip;clip.className=`afx-meter-clip${reading.clipped?' active':''}`;
      clip.disabled=!reading.clipped;clip.setAttribute('aria-pressed',String(reading.clipped));
    }
    function renderSlot(state,document,channel,slot,parent){
      const holder=document.createElement('div');holder.className='afx-live-meters';
      holder.dataset.channel=String(channel);holder.dataset.slot=String(slot);
      draw(state,document,channel,slot,holder);parent.appendChild(holder);
    }
    function refresh(state,document,parent){
      for(const holder of parent.querySelectorAll('.afx-live-meters')){
        draw(state,document,Number(holder.dataset.channel),Number(holder.dataset.slot),holder);
      }
    }
    return Object.freeze({update,renderSlot,refresh,tracker});
  }
  return Object.freeze({...createPanel(),createPanel});
});
