/* Stock cyclic channel enablement. No transport, timers or device writes. */
(function(root,factory){const api=factory();if(typeof module==='object')module.exports=api;else root.RoutingAvailability=api;})(typeof window==='object'?window:globalThis,function(){
  'use strict';
  function adatCount(state){
    const value=state?.routing_availability,epoch=state?.device_epoch;
    if(typeof epoch!=='string'||!/^\d{1,20}$/.test(epoch)||epoch[0]==='0'||BigInt(epoch)>18446744073709551615n
      ||state.read_hydration_epoch!==epoch||value?.device_epoch!==epoch
      ||!Number.isInteger(value.adat_channels)||value.adat_channels<0||value.adat_channels>8)return null;
    return value.adat_channels;
  }
  function enabled(state,group,index){
    if(!Number.isInteger(index)||index<0)return false;
    if(!['ADAT_IN0','ADAT_OUT0'].includes(group))return true;
    const count=adatCount(state);
    return count!==null&&index<count;
  }
  // Mixers and AFX channels are the only routes with an input and an output.
  function processor(group,index){
    const mix=/^MIXER_(?:IN|OUT)([0-3])$/.exec(group);
    if(mix)return `Mixer ${Number(mix[1])+1}`;
    return group==='AFX_IN0'||group==='AFX_OUT0'?`AFX ${index+1}`:null;
  }
  // Name the loop a route would close through mixers and AFX, or return ''.
  // The entry being replaced is left out, so re-patching never trips on itself.
  function feedbackLoop(state,destination,index,source,channel){
    const from=processor(source,channel),to=processor(destination,index);
    if(!from||!to)return '';
    if(from===to)return `${from} would feed its own input`;
    const wires=new Map((state?.routing_sources||[]).map(g=>[g.wire_index,g.group_id])),next=new Map();
    for(const bank of state?.routing_banks||[])for(const entry of bank.entries||[]){
      if(bank.group_id===destination&&entry.entry_index===index)continue;
      const a=processor(wires.get(entry.raw?.in_periph_id),entry.raw?.in_chann),b=processor(bank.group_id,entry.entry_index);
      if(a&&b&&a!==b)(next.get(a)||next.set(a,new Set()).get(a)).add(b);
    }
    for(const seen=new Set([to]),queue=[to];queue.length;){
      const node=queue.shift();
      if(node===from)return `${from} → ${to} would close a feedback loop`;
      for(const n of next.get(node)||[])if(!seen.has(n)){seen.add(n);queue.push(n);}
    }
    return '';
  }
  function requireRoute(state,epoch,destination,index,source,channel){
    if(state?.device_epoch!==epoch||state.read_hydration_epoch!==epoch)throw Error('Connection changed; reopen routing.');
    if(!enabled(state,destination,index)||!enabled(state,source,channel))throw Error('ADAT channel availability changed or is unavailable; reopen routing.');
    const loop=feedbackLoop(state,destination,index,source,channel);
    if(loop)throw Error(loop);
  }
  return Object.freeze({adatCount,enabled,feedbackLoop,requireRoute});
});
