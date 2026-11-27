/* Stock line-output trim semantics and observed meter banks. No polling GETs. */
(function(root,factory){
  const api=factory();
  if(typeof module==='object'&&module.exports) module.exports=api;
  else root.TrimMeterPanel=api;
})(typeof window==='object'?window:globalThis,function(){
  'use strict';
  const assert=(v,m)=>{if(!v)throw new Error(m);};
  function trim(configs){
    const value=configs?.find?.(v=>v.trim_id===1);
    assert(value && [0,1].includes(value.control) && Array.isArray(value.levels) && value.levels.length===4,'Current line-output trim table unavailable');
    const cents=value.levels.map(v=>{
      assert(Number.isInteger(v.whole)&&Number.isInteger(v.fract)&&v.whole>=0&&v.fract>=0&&v.fract<100,'Unrecognized trim byte values');
      const n=v.whole*100+v.fract;assert(n<=600,'Unrecognized trim range');return n;
    });
    return {control:value.control,levelsCentiDb:cents,referenceDbu:cents.map(n=>20-n/100)};
  }
  function proposal(control,referenceDbu){
    assert([0,1].includes(control),'Invalid trim control mode');
    assert(Array.isArray(referenceDbu)&&referenceDbu.length===4,'Four trim levels required');
    const levelsCentiDb=referenceDbu.map(v=>{assert(Number.isFinite(v)&&v>=14&&v<=20,'Line-output reference must be 14–20 dBu');return Math.round((20-v)*100);});
    return {control,levelsCentiDb};
  }
  function tracker(){
    let epoch=null,source=null,values=new Map();
    return {
      update(token,data){
        if(epoch!==token){values.clear();epoch=token;source=data?.source;}
        const sourceChanged=source!==data?.source;source=data?.source;
        const groups=(data?.groups||[]).map(g=>({...g,meters:g.meters.map(m=>{
          const key=`${g.id}:${m.position}`,old=values.get(key);
          // Stock applies a clip only when the raw peak changes to zero. A
          // reset must survive another render/report containing that same zero.
          const changed=!old||old.raw!==m.raw;
          const previousHold=sourceChanged&&g.id==='dynamic'?0:old?.held??0;
          const next={...m,held:Math.max(previousHold,m.level),clipped:Boolean(old?.clipped||(changed&&m.clip))};
          values.set(key,next);return next;
        })}));
        // An unavailable group is hidden, not a clip reset. Keep its latch until
        // data returns in this epoch, as the stock model does for missing fields.
        return groups;
      },
      reset(){for(const value of values.values()){value.held=value.level;value.clipped=false;}},
      resetClip(group,position){
        for(const [key,value] of values)if(group==null||key===`${group}:${position}`||(position==null&&key.startsWith(group+':')))value.clipped=false;
      }
    };
  }
  return {trim,proposal,tracker};
});
