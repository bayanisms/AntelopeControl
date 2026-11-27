(function(root,factory){const api=factory();if(typeof module==='object')module.exports=api;else root.MeterBank=api;})(typeof window==='object'?window:globalThis,function(){
 'use strict';
 // Stock USB metering reports two banks of 16 positions: bank 0 (USER_BANK_A,
 // /pm_bank_src/0, the `dynamic` group) and bank 1 (MIXER, /pm_bank_src/1, the
 // `mixer` group). Both report the same 0–22 source enum, but stock only ever
 // switches bank 0, so only bank 0 gets a plan; bank 1 is created with none
 // and just observes what the device reports. Computer playback and every
 // output only report levels while a bank selects them, so bank 0 time-shares
 // between the sources its plan needs and holds each one's last settled reading.
 //
 // A switch is confirmed in ~50 ms but the bank keeps reporting the previous
 // source's peaks for up to ~300 ms (measured on a Discrete 4, 2026-11-13: 12
 // switches, 120-300 ms from send), so readings only count after SETTLE_MS.
 // A meter only moves while the bank sits on its source, so what matters is
 // how soon the bank comes back, not how long it stays: a visit is the settle
 // time plus a few 33 ms polls (DWELL_MS, SHORT_DWELL_MS for plans with more
 // than two playing sources), and each reading is held until the rotation
 // returns. Two playing outputs each refresh about once a second.
 //
 // An output's meter sits before its volume and mute, so it reads the same as
 // the source routed to it (measured on a Discrete 4, 2026-11-25, for the four
 // mixers). outputTap() names that source, so outputs fed by one source share
 // one reading and one place in the rotation and move together.
 //
 // Most banked sources are usually silent (unused headphone outs, no computer
 // playback), and a meter that shares the bank equally with them only moves
 // once per rotation. So the rotation follows the signal: a source that reads
 // silent is left after QUIET_DWELL_MS, and while some sources carry signal
 // each pass visits all of those and only PROBES of the silent ones, so a
 // playing output is back on the bank about every second while a silent one
 // is still checked every few seconds for signal starting. Visits are short
 // enough to land in a gap in the music, so a source that has carried signal
 // only counts as silent after QUIET_AFTER silent visits in a row.
 //
 // Refusals that only mean "not now" (owner busy, hydration, recovery, epoch
 // change, closing) back off and retry. A source refused twice for any other
 // reason is set aside for REJECT_MS and then tried again, so one bad patch
 // never hides a meter for the rest of the session. "Already has this value"
 // means the bank is already there and counts as a switch.
 const SETTLE_MS=350,DWELL_MS=520,SHORT_DWELL_MS=480,QUIET_DWELL_MS=420,PROBES=1,QUIET_AFTER=2,SWITCH_MS=80,STALL_MS=3000,FRESH_MS=3000,LIVE_MS=1000,
  EXTERNAL_MS=1000,RETRY_MS=2000,REJECT_AFTER=2,REJECT_MS=30000,DEFAULT=14;
 const TRANSIENT=/busy|retry|not ready|timed out|epoch|recovery|closing|cancelled|unavailable|quiescence/i,
  UNCHANGED=/already has this value/i;
 const valid=v=>Number.isInteger(v)&&v>=0&&v<=22;
 // Outputs in volume order: Monitor, Headphones 1-4, Line out. `bank` is the
 // routing destination bank, `source` the output's own meter source.
 const OUTPUTS=Object.freeze([[5,14,2],[1,10,2],[2,11,2],[3,12,2],[4,13,2],[0,9,4]].map(([bank,source,channels])=>Object.freeze({bank,source,channels})));
 // Routing sources whose meter positions are known to follow the routed
 // channel: Mixer 1-4 (measured) and computer playback (the USB strip meters
 // already read it that way). Anything else keeps the output's own source.
 const ROUTED=new Set([1,5,6,7,8]);
 // Where to read output `index`'s level: {source, positions, routed}. `rows`
 // is the output's routing, one {in_periph_id,in_chann} or [periph,chan] per
 // channel. Mixed or unknown routing falls back to the output's own source.
 function outputTap(index,rows){
  const out=OUTPUTS[index];if(!out)return null;
  const own={source:out.source,positions:Array.from({length:out.channels},(_,i)=>i),routed:false};
  if(!Array.isArray(rows)||rows.length<out.channels)return own;
  let source=null;const positions=[];
  for(let i=0;i<out.channels;i++){
   const row=rows[i],pair=Array.isArray(row);
   if(!pair&&(row===null||typeof row!=='object'))return own;
   const periph=pair?row[0]:row.in_periph_id,chan=pair?row[1]:row.in_chann;
   if(!Number.isInteger(periph)||!ROUTED.has(periph)||!Number.isInteger(chan)||chan<0||chan>15||(source!==null&&periph!==source))return own;
   source=periph;positions.push(chan);
  }
  return {source,positions,routed:true};
 }
 const sourceOf=v=>v===null||v===undefined||v===''?null:valid(Number(v))?Number(v):null;
 function create({now=()=>Date.now(),select,bank=0}={}){
  if(typeof select!=='function')throw new TypeError('MeterBank needs a select(source) function');
  if(bank!==0&&bank!==1)throw new RangeError('MeterBank bank must be 0 or 1');
  const selectorOf=m=>bank===1?m?.mixer_source:m?.source,GROUP=bank===1?'mixer':'dynamic',FALLBACK=bank===1?[]:[DEFAULT];
  let plan=FALLBACK.slice(),pinned=null,target=null,switchedAt=-Infinity,settled=false,inflight=false,retryAt=-Infinity,selecting=null;
  const cache=new Map(),failures=new Map(),rejected=new Map(),quiet=new Set(),heard=new Set(),silentVisits=new Map();
  let queue=[],lastProbe=null,visitPeak=0;
  const loudest=m=>{let v=0;for(const row of m?.groups?.find(g=>g.id===GROUP)?.meters||[])v=Math.max(v,Number(row.level)||0);return v;};
  const benched=(s,t=now())=>rejected.has(s)&&t<rejected.get(s);
  const desired=()=>{const t=now();return (pinned!==null?[pinned]:plan).filter(s=>!benched(s,t));};
  const dwell=()=>quiet.has(target)?QUIET_DWELL_MS:desired().filter(s=>!quiet.has(s)).length>2?SHORT_DWELL_MS:DWELL_MS;
  // How long a held reading stays usable: one full revisit interval. With
  // loud and silent sources mixed, a silent one only comes round every
  // ceil(silent/PROBES) passes, which is longer than one plain rotation.
  const fresh=()=>{
   const want=desired(),loud=want.filter(s=>!quiet.has(s)).length,silent=want.length-loud;
   let cycle=want.length*(DWELL_MS+SWITCH_MS);
   if(loud&&silent){
    const probes=Math.min(PROBES,silent),loudDwell=(loud>2?SHORT_DWELL_MS:DWELL_MS)+SWITCH_MS;
    cycle=Math.max(cycle,Math.ceil(silent/PROBES)*(loud*loudDwell+probes*(QUIET_DWELL_MS+SWITCH_MS)));
   }
   return Math.max(FRESH_MS,cycle+1000);
  };
  // The next source after `target`: plain round robin while every source is
  // in the same state, otherwise passes of every source with signal followed
  // by the next PROBES silent ones.
  function following(want){
   const loud=want.filter(s=>!quiet.has(s)),silent=want.filter(s=>quiet.has(s));
   if(!loud.length||!silent.length){queue=[];return want[(want.indexOf(target)+1)%want.length];}
   for(let guard=0;guard<2*want.length+2;guard++){
    if(!queue.length){
     const from=silent.indexOf(lastProbe)+1,probes=[];
     for(let i=0;i<Math.min(PROBES,silent.length);i++)probes.push(silent[(from+i)%silent.length]);
     lastProbe=probes[probes.length-1];
     queue=[...loud,...probes];
    }
    const next=queue.shift();
    if(next!==target&&want.includes(next))return next;
   }
   return want[(want.indexOf(target)+1)%want.length];
  }
  // Called as the bank leaves `target`: a settled visit with no signal counts
  // towards calling the source silent.
  function endVisit(){
   if(target===null||!settled||visitPeak>0)return;
   const n=(silentVisits.get(target)||0)+1;silentVisits.set(target,n);
   if(n>=QUIET_AFTER||!heard.has(target))quiet.add(target);
  }
  function setPlan(sources){
   const next=[...new Set((Array.isArray(sources)?sources:[sources]).map(sourceOf).filter(v=>v!==null))];
   if(!next.length)next.push(...FALLBACK);
   if(next.join()!==plan.join())plan=next;
   return plan.slice();
  }
  function pin(source){pinned=sourceOf(source);return pinned;}
  function observe(metering){
   const source=selectorOf(metering);
   if(inflight||!valid(source))return;
   const t=now();
   if(target===null){target=source;switchedAt=-Infinity;}
   else if(source!==target){
    // Our own switch may not have reached the snapshot yet; anything older
    // is the bank being changed elsewhere (front panel or another client).
    if(t-switchedAt<EXTERNAL_MS)return;
    endVisit();target=source;switchedAt=t;settled=false;visitPeak=0;return;
   }
   if(t-switchedAt<SETTLE_MS)return;
   settled=true;cache.set(target,{metering,at:t});
   visitPeak=Math.max(visitPeak,loudest(metering));
   if(visitPeak>0){quiet.delete(target);heard.add(target);silentVisits.delete(target);}else if(!heard.has(target))quiet.add(target);
  }
  async function tick(ready){
   if(inflight||!ready)return false;
   const t=now(),want=desired();
   if(!want.length||t<retryAt)return false;
   let next;
   if(want.length===1){next=want[0];if(next===target)return false;}
   else{
    const at=want.indexOf(target);
    if(at<0)next=want[0];
    else{
     if(t-switchedAt<(settled?dwell():STALL_MS))return false;
     next=following(want);
    }
   }
   inflight=true;
   const switched=()=>{endVisit();failures.delete(next);rejected.delete(next);target=next;switchedAt=now();settled=false;visitPeak=0;return true;};
   try{
    selecting=select(next);await selecting;
    return switched();
   }catch(error){
    const message=String(error?.message??error);
    if(UNCHANGED.test(message))return switched();
    if(!TRANSIENT.test(message)){
     const count=(failures.get(next)||0)+1;failures.set(next,count);
     if(count>=REJECT_AFTER)rejected.set(next,now()+REJECT_MS);
    }
    retryAt=now()+RETRY_MS;return false;
   }finally{inflight=false;selecting=null;}
  }
  // Settles once the switch in flight has finished, however it ended.
  function idle(){return Promise.resolve(selecting).then(()=>{},()=>{});}
  function age(source){const entry=cache.get(sourceOf(source));return entry?now()-entry.at:Infinity;}
  function reading(source){return age(source)<=fresh()?cache.get(sourceOf(source)).metering:null;}
  // True while the bank sits on this source and its readings are current,
  // not a value held from an earlier visit.
  function live(source){const s=sourceOf(source);return s!==null&&target===s&&settled&&!inflight&&age(s)<=LIVE_MS;}
  function meters(source,group=GROUP){return reading(source)?.groups?.find(g=>g.id===group)?.meters||null;}
  // Highest held level across the given positions, or null when the source
  // has no fresh settled reading.
  function level(source,positions){
   const rows=meters(source);if(!rows)return null;
   let best=null;
   for(const row of rows)if(positions.includes(row.position)){const v=Number(row.level)||0;best=best===null?v:Math.max(best,v);}
   return best;
  }
  function display(){const s=pinned!==null?pinned:plan[0];return s===undefined?null:reading(s);}
  function reset(){cache.clear();failures.clear();rejected.clear();quiet.clear();heard.clear();silentVisits.clear();queue=[];lastProbe=null;visitPeak=0;target=null;switchedAt=-Infinity;settled=false;retryAt=-Infinity;}
  function state(){return {bank,plan:plan.slice(),pinned,target,settled,inflight,
   cached:[...cache.keys()].sort((a,b)=>a-b),quiet:[...quiet].sort((a,b)=>a-b),rejected:[...rejected.keys()].filter(s=>benched(s)).sort((a,b)=>a-b)};}
  return Object.freeze({bank,group:GROUP,setPlan,pin,observe,tick,idle,reading,live,age,meters,level,display,reset,state});
 }
 return Object.freeze({create,outputTap,OUTPUTS,SETTLE_MS,DWELL_MS,SHORT_DWELL_MS,QUIET_DWELL_MS,PROBES,QUIET_AFTER,FRESH_MS,LIVE_MS,RETRY_MS,REJECT_MS,DEFAULT});
});
