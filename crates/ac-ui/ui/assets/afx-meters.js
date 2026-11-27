/* Confirmed stock value conversions. Pure projection; no transport or writes. */
(function(root,factory){
  if(typeof module==='object'&&module.exports)module.exports=factory(require('./afx-meter-catalog.js'));
  else root.AfxMeters=factory(root.AfxMeterCatalog);
})(typeof globalThis!=='undefined'?globalThis:this,function(catalog){
  'use strict';
  function assert(value,message){if(!value)throw Error(message);}
  function byte(value){assert(Number.isInteger(value)&&value>=0&&value<=255,'Meter sample must be one byte');return value;}
  function monotonicNow(){return globalThis.performance?.now?.();}
  function values(typeId,peakRaw,reductionRaw,bypassed,tapeMode=0){
    assert(Number.isInteger(typeId)&&Object.prototype.hasOwnProperty.call(catalog?.effects||{},typeId),'Unknown stock meter footprint');
    const specs=catalog?.effects?.[typeId];
    assert(specs,'Unknown stock meter footprint');
    byte(peakRaw);byte(reductionRaw);
    assert(typeof bypassed==='boolean','Observed bypass state required');
    assert(tapeMode===0||tapeMode===1,'Unknown Reel meter mode');
    const result={};
    for(const [name,spec] of Object.entries(specs)){
      const out={value:null,clip_set:false,clip_reset:false};
      let raw=name==='peakmeter'?peakRaw:reductionRaw;
      if(Number(typeId)===64&&name!=='peakmeter')raw=name==='exp_meter'?(raw&15):(raw>>4);
      if(bypassed){
        if(name==='peakmeter'){out.value=spec.initial;out.clip_reset=true;}
        else out.value=spec.min;
      }else if(spec.clip_only){
        out.clip_set=raw===0;
      }else{
        let converted=raw;
        if(name==='peakmeter'&&spec.tape)converted=Math.max(raw,catalog.tape_behaviors[tapeMode].clip);
        else if(name!=='peakmeter'){
          if(spec.converter==='quarter')converted=raw/4;
          else if(spec.converter==='percentage')converted=Math.trunc(100*(1-Math.pow(10,-raw/20/4)));
        }
        out.value=Math.max(spec.min,Math.min(spec.max,converted));
        if(name==='peakmeter'&&(spec.clip_on_min||spec.tape)){
          out.clip_set=converted===(spec.tape?catalog.tape_behaviors[tapeMode].clip:spec.min);
        }
      }
      if(out.value===null)out.level=null;
      else if(spec.borders){
        out.leds=spec.borders.map(border=>spec.lit_when==='ge'?out.value>=border:out.value<border);
        out.level=out.leds.filter(Boolean).length/out.leds.length;
      }else{
        const normal=(out.value-spec.min)/(spec.max-spec.min);
        out.level=spec.reverse?1-normal:normal;
      }
      result[name]=out;
    }
    return result;
  }
  function createTracker(){
    let epoch='0',generation=null,observation=null,deadline=0,lastRevision=null,lastClock=-Infinity;
    const acknowledgements=new Map();
    const count=(v,zero=false)=>typeof v==='string'&&(zero?/^(0|[1-9][0-9]*)$/:/^[1-9][0-9]*$/).test(v);
    const identity=row=>`${row.channel}:${row.slot}:${row.type_id}:${row.inst}`;
    function matches(row,channels){
      const channel=channels?.find(c=>c.strip_id===row.channel),slot=channel?.slots?.[row.slot];
      return Number.isInteger(row.channel)&&row.channel>=0&&row.channel<36&&Number.isInteger(row.slot)&&row.slot>=0&&row.slot<4
        &&slot?.type_id===row.type_id&&slot?.inst===row.inst;
    }
    function clockValid(now){
      const valid=typeof now==='number'&&Number.isFinite(now)&&now>=0&&now>=lastClock;
      if(typeof now==='number'&&Number.isFinite(now)&&now>=0)lastClock=now;
      if(!valid){observation=null;deadline=0;}
      return valid;
    }
    function ingest(next,nextEpoch,channels,now=monotonicNow()){
      if(epoch!==nextEpoch){epoch=nextEpoch;generation=null;observation=null;deadline=0;lastRevision=null;acknowledgements.clear();}
      if(!clockValid(now))return;
      if(!next){observation=null;return;}
      if(!count(epoch)||next.epoch!==epoch||!count(next.generation)||!count(next.revision)
        ||!Number.isInteger(next.age_ms)||next.age_ms<0||next.age_ms>750||!Array.isArray(next.readings)||next.readings.length>144){observation=null;deadline=0;return;}
      if(generation!==null&&BigInt(next.generation)<BigInt(generation))return;
      if(generation===next.generation&&lastRevision&&BigInt(next.revision)<BigInt(lastRevision))return;
      const seen=new Set();
      for(const row of next.readings){
        if(!matches(row,channels)||!count(row.clip_revision,true)||!Number.isInteger(row.peak_raw)||row.peak_raw<0||row.peak_raw>255
          ||!Number.isInteger(row.gain_reduction_raw)||row.gain_reduction_raw<0||row.gain_reduction_raw>255
          ||BigInt(row.clip_revision)>BigInt(next.revision)||seen.has(`${row.channel}:${row.slot}`)){observation=null;deadline=0;return;}
        seen.add(`${row.channel}:${row.slot}`);
      }
      if(generation!==next.generation){generation=next.generation;lastRevision=null;deadline=0;acknowledgements.clear();}
      const nextDeadline=now+750-next.age_ms;
      deadline=lastRevision===next.revision?Math.min(deadline,nextDeadline):nextDeadline;
      lastRevision=next.revision;
      observation=next;
    }
    function reading(channel,slot,channels,now=monotonicNow()){
      if(!clockValid(now)||!observation||now>=deadline)return null;
      const row=observation.readings.find(r=>r.channel===channel&&r.slot===slot);
      if(!row||!matches(row,channels)||![0,1].includes(row.enabled)||(row.type_id===46&&![0,1].includes(row.meter_select)))return null;
      try{
        const context=`${epoch}:${generation}:${identity(row)}`,projected=values(row.type_id,row.peak_raw,row.gain_reduction_raw,row.enabled===0,row.type_id===46?row.meter_select:0);
        return {context,meters:projected,bypassed:row.enabled===0,
          clipped:row.enabled===1&&BigInt(row.clip_revision)>BigInt(acknowledgements.get(context)||'0'),
          clipRevision:row.clip_revision};
      }catch(_){return null;}
    }
    function reset(channel,slot,channels,context,now=monotonicNow()){
      const current=reading(channel,slot,channels,now);
      if(!current||current.context!==context)return false;
      acknowledgements.set(context,current.clipRevision);return true;
    }
    return Object.freeze({ingest,reading,reset,remaining:(now=monotonicNow())=>clockValid(now)&&observation?Math.max(0,deadline-now):0});
  }
  return Object.freeze({values,createTracker,monotonicNow});
});
