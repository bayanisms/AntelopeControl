// Console skin: desk selection, meter-bridge VU/PPM needles and themed bar meters.
// Loaded in <head> so the desk class is on <html> before first paint; drawMeter() calls into it.
(function(){
  'use strict';
  const STORE='ac-console-desk';
  const DESKS={neve:{cls:'t-neve',label:'Blue',meter:'vu'},api:{cls:'t-api',label:'Black',meter:'vu'},hel:{cls:'t-hel',label:'Silver',meter:'ppm'}};
  const BAR={
    neve:{bg:'#070605',off:'#1c1a17',green:'#4fae55',amber:'#e7b24c',red:'#d2402e',peak:'#fff3d6'},
    api:{bg:'#050505',off:'#1b1b1c',green:'#43b04f',amber:'#f0a93a',red:'#e0352a',peak:'#ffffff'},
    hel:{bg:'#0b0a09',off:'#24221f',green:'#6fae5a',amber:'#e6b85a',red:'#e05a3a',peak:'#fbf7ea'}
  };

  function readDesk(){try{const v=localStorage.getItem(STORE);return DESKS[v]?v:'hel';}catch(_){return 'hel';}}
  function saveDesk(v){try{localStorage.setItem(STORE,v);}catch(_){}}
  let desk=readDesk();
  const root=document.documentElement;
  function applyClass(){Object.values(DESKS).forEach(d=>root.classList.remove(d.cls));root.classList.add(DESKS[desk].cls);}
  applyClass();

  // Meter faces: pivot at (50,78), below the shroud. VU for Blue and Black, PPM 1-7 for Silver.
  const P=(a,r)=>{const z=a*Math.PI/180;return [(50+r*Math.sin(z)).toFixed(2),(78-r*Math.cos(z)).toFixed(2)];};
  const arc=(a0,a1,r)=>{const a=P(a0,r),b=P(a1,r);return `M${a[0]} ${a[1]} A${r} ${r} 0 0 1 ${b[0]} ${b[1]}`;};
  const tick=(a,r0,r1)=>{const p=P(a,r0),q=P(a,r1);return `M${p[0]} ${p[1]}L${q[0]} ${q[1]}`;};
  const vuAng=db=>-42+Math.min(1,Math.pow(10,db/20)/1.4125)*84;
  const ppmAng=mark=>-42+(mark-1)*14;
  function faceSvg(kind){
    let ticks='',red='',arcD,nums,lab;
    if(kind==='ppm'){
      lab='PPM';arcD=arc(ppmAng(1),ppmAng(7),55);nums=[];
      for(let m=1;m<=7;m++){ticks+=tick(ppmAng(m),55,62);if(m<7)ticks+=tick(ppmAng(m+.5),55,58);nums.push([ppmAng(m),String(m),false]);}
    }else{
      lab='VU';arcD=arc(vuAng(-20),vuAng(0),55);red=arc(vuAng(0),vuAng(3),57);
      [-20,-10,-7,-5,-3,-2,-1,0,1,2,3].forEach(db=>{ticks+=tick(vuAng(db),55,[-20,-10,-5,0,3].includes(db)?62:59);});
      nums=[[-20,'20'],[-10,'10'],[-7,'7'],[-5,'5'],[-3,'3'],[0,'0'],[3,'+3']].map(n=>[vuAng(n[0]),n[1],n[0]>=0]);
    }
    const text=nums.map(([a,t,hot])=>{const p=P(a,69);return `<text x="${p[0]}" y="${(Number(p[1])+3).toFixed(2)}"${hot?' class="hot"':''}>${t}</text>`;}).join('');
    return `<rect class="vf" x="0" y="0" width="100" height="64"/><path class="va" d="${arcD}"/>${red?`<path class="vr" d="${red}"/>`:''}<path class="vt" d="${ticks}"/>${text}<text class="vlab" x="50" y="47">${lab}</text><line class="vn" x1="50" y1="78" x2="50" y2="14" transform="rotate(-42 50 78)"/><rect class="vc" x="0" y="53" width="100" height="11"/>`;
  }
  const faces={};
  const face=kind=>faces[kind]||(faces[kind]=faceSvg(kind));

  const DEFS=`<svg class="vu-defs" width="0" height="0" aria-hidden="true" focusable="false"><defs>
<radialGradient id="vuf-neve" cx="50%" cy="85%" r="90%"><stop offset="0" stop-color="#ffedb0"/><stop offset="0.6" stop-color="#f3d27e"/><stop offset="1" stop-color="#d9ac52"/></radialGradient>
<linearGradient id="vuf-api" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#fbfaf5"/><stop offset="1" stop-color="#e2dfd5"/></linearGradient>
<linearGradient id="vuf-hel" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#1d1d1c"/><stop offset="1" stop-color="#0a0a0a"/></linearGradient>
<radialGradient id="dome" cx="36%" cy="30%" r="75%"><stop offset="0" stop-color="#fff" stop-opacity=".6"/><stop offset=".45" stop-color="#fff" stop-opacity="0"/><stop offset="1" stop-color="#000" stop-opacity=".45"/></radialGradient>
<linearGradient id="bake" x1="0" y1="0" x2=".4" y2="1"><stop offset="0" stop-color="#4a4643"/><stop offset=".5" stop-color="#1c1a19"/><stop offset="1" stop-color="#0a0909"/></linearGradient>
</defs></svg>`;

  // Needle angle from the bar meter's normalised value (0..1 over 60 dB, 1 = 0 dBFS; 0 VU = -18 dBFS).
  function angleFor(kind,val){
    const db=Math.max(-40,Math.min(5,(val-1)*60+18));
    return kind==='ppm'?ppmAng(Math.max(.7,4+db/4)):vuAng(db);
  }
  function bridgeFor(strip){
    let bridge=strip.querySelector(':scope>.vu-bridge');
    if(!bridge){
      bridge=document.createElement('div');bridge.className='vu-bridge';bridge.setAttribute('aria-hidden','true');
      const glabel=strip.firstElementChild?.classList.contains('glabel')?strip.firstElementChild:null;
      glabel?glabel.after(bridge):strip.insertBefore(bridge,strip.firstChild);
    }
    const kind=DESKS[desk].meter;
    if(bridge.dataset.kind!==kind){
      bridge.dataset.kind=kind;
      bridge.innerHTML=`<span class="vu-face"><svg class="vu" viewBox="0 0 100 64" preserveAspectRatio="xMidYMid slice">${face(kind)}</svg><span class="lamp peak"></span></span>`;
      bridge._needle=bridge.querySelector('.vn');bridge._lamp=bridge.querySelector('.lamp');bridge._peakUntil=0;if(bridge._motion)bridge._motion.angle=null;
    }
    return bridge;
  }
  // Peak lamp latches for 800 ms once the bar meter reaches its top segment.
  function peakLamp(bridge,val,peak){
    const now=performance.now();
    if(Math.max(val||0,peak||0)>=.95)bridge._peakUntil=now+800;
    const lit=now<bridge._peakUntil;
    if(lit!==bridge._lampLit){bridge._lampLit=lit;bridge._lamp.classList.toggle('r',lit);}
  }
  // Meter ballistics run once per animation frame instead of once per reading,
  // so needles and bars glide between the 33 ms meter polls rather than
  // stepping. Each target eases with its own attack and release time constants
  // (ms); a tracked item is dropped once it settles or leaves the page.
  // Needles and bars share one attack/release so a VU and the strip bar fed by
// the same reading move together.
const BALLISTICS={vu:[12,110],ppm:[12,110],bar:[12,110]};
  // requestedAt lets track() re-arm the loop if a requested frame never ran.
  const live=new Set();let frameId=0,lastFrame=0,requestedAt=0;
  function ease(cur,target,dt,[attack,release]){return target+(cur-target)*Math.exp(-dt/(target>cur?attack:release));}
  function frame(t){
    const dt=lastFrame?Math.min(100,t-lastFrame):16;lastFrame=t;frameId=0;
    for(const item of live)if(!item.node.isConnected||!item.step(dt,t))live.delete(item);
    if(live.size){frameId=requestAnimationFrame(frame);requestedAt=performance.now();}else lastFrame=0;
  }
  // Without requestAnimationFrame (tests) an item jumps straight to its target.
  function track(item){
    if(typeof requestAnimationFrame!=='function'){item.step(1e6,performance.now());return;}
    live.add(item);
    if(frameId&&performance.now()-requestedAt<500)return;
    if(frameId)cancelAnimationFrame(frameId);
    frameId=requestAnimationFrame(frame);requestedAt=performance.now();
  }
  function needleMotion(node,needleEl){
    // angle stays null until the first reading, which places the needle
    // directly; only later readings glide, so a rebuilt strip shows its
    // level at once instead of sweeping down from an invented rest angle.
    const item={node,angle:null,target:-42,kind:'vu',step(dt){
      const next=this.angle===null?this.target:ease(this.angle,this.target,dt,BALLISTICS[this.kind]);
      const moving=Math.abs(next-this.target)>.05;
      this.angle=moving?next:this.target;
      this.needle().setAttribute('transform',`rotate(${this.angle.toFixed(2)} 50 78)`);
      return moving;
    },needle:needleEl};
    return item;
  }
  function needle(meterEl,val,peak){
    const strip=meterEl?.closest?.('.strip');if(!strip)return;
    const bridge=bridgeFor(strip),kind=bridge.dataset.kind;
    peakLamp(bridge,val,peak);
    const motion=bridge._motion||(bridge._motion=needleMotion(bridge,()=>bridge._needle));
    // PPM reads the held peak with a fast rise; VU averages with its slower ballistics.
    motion.kind=kind;motion.target=angleFor(kind,kind==='ppm'?Math.max(val||0,peak||0):(val||0));
    if(motion.angle===null){motion.step(0);return;}
    track(motion);
  }

  // Master-section meters are standalone SVGs; each keeps its own needle angle.
  function masterNeedle(svg,val,peak){
    if(!svg)return;
    const kind=DESKS[desk].meter;
    if(svg.dataset.kind!==kind){svg.dataset.kind=kind;svg.innerHTML=face(kind);if(svg._motion)svg._motion.angle=null;}
    const motion=svg._motion||(svg._motion=needleMotion(svg,()=>svg.querySelector('.vn')));
    motion.kind=kind;motion.target=angleFor(kind,kind==='ppm'?Math.max(val||0,peak||0):(val||0));
    if(motion.angle===null){motion.step(0);return;}
    track(motion);
  }
  // Bar meter motion: the level eases like a needle and the peak marker holds
  // for a second before falling, never below the bar. paint(level, peak) draws.
  const PEAK_HOLD_MS=1000,PEAK_FALL_PER_MS=.0006;
  function bar(node,val,paint){
    const motion=node._bar||(node._bar={node,level:0,target:0,peak:0,peakAt:0,drawn:[],paint,step(dt,t){
      this.level=ease(this.level,this.target,dt,BALLISTICS.bar);
      if(Math.abs(this.level-this.target)<.002)this.level=this.target;
      if(this.target>=this.peak){this.peak=this.target;this.peakAt=t;}
      else if(t-this.peakAt>PEAK_HOLD_MS)this.peak=Math.max(this.level,this.peak-dt*PEAK_FALL_PER_MS);
      if(this.level!==this.drawn[0]||this.peak!==this.drawn[1]||desk!==this.drawn[2]){this.drawn=[this.level,this.peak,desk];this.paint(this.level,this.peak);}
      return this.level!==this.target||this.peak>this.level+.002;
    }});
    motion.paint=paint;motion.target=Math.max(0,Math.min(1,Number(val)||0));
    track(motion);
  }
  // Bakelite pointer knob: 11 engraved ticks, skirt, and a rotating pointer group (`.kp`).
  let KT='';
  for(let t=0;t<=10;t++){const q=(-135+t*27)*Math.PI/180;KT+=`M${(50+44*Math.sin(q)).toFixed(2)} ${(50-44*Math.cos(q)).toFixed(2)}L${(50+49*Math.sin(q)).toFixed(2)} ${(50-49*Math.cos(q)).toFixed(2)}`;}
  function knobSvg(size,stroke=3){
    return `<svg width="${size}" height="${size}" viewBox="0 0 100 100" aria-hidden="true"><path class="tk" d="${KT}"/><circle cx="50" cy="50" r="31" fill="url(#bake)" stroke="#000" stroke-width="1.2"/><circle cx="50" cy="50" r="31" fill="url(#dome)" opacity=".35"/><g class="kp"><path d="M50 7 C57 7 61 27 62 43 C63 56 58 64 50 64 C42 64 37 56 38 43 C39 27 43 7 50 7 Z" fill="url(#bake)" stroke="#000" stroke-width="1.2"/><line x1="50" y1="12" x2="50" y2="38" stroke="#f3eee0" stroke-width="${stroke}" stroke-linecap="round"/></g></svg>`;
  }

  function syncSelector(){
    document.querySelectorAll('.desk-sel button[data-desk]').forEach(b=>{const on=b.dataset.desk===desk;b.classList.toggle('on',on);b.setAttribute('aria-pressed',String(on));});
  }
  function setDesk(next){
    if(!DESKS[next]||next===desk)return;
    desk=next;saveDesk(desk);applyClass();syncSelector();
    // Bridges rebuild their face lazily on the next meter frame; idle strips get redrawn here.
    document.querySelectorAll('.vu-bridge').forEach(b=>b.remove());
    document.querySelectorAll('.master svg.vu').forEach(v=>{delete v.dataset.kind;});
    window.refresh?.(true);
  }
  function mountSelector(){
    const host=document.getElementById('settingsTheme')||document.querySelector('.topbar');if(!host||host.querySelector('.desk-sel'))return;
    const wrap=document.createElement('div');wrap.className='desk-sel';wrap.setAttribute('role','group');wrap.setAttribute('aria-label','Theme');
    wrap.innerHTML=`${Object.entries(DESKS).map(([k,d])=>`<button type="button" data-desk="${k}">${d.label}</button>`).join('')}`;
    wrap.addEventListener('click',e=>{const b=e.target.closest('button[data-desk]');if(b)setDesk(b.dataset.desk);});
    host.appendChild(wrap);
    syncSelector();
  }
  function mount(){
    if(!document.querySelector('.vu-defs'))document.body.insertAdjacentHTML('afterbegin',DEFS);
    mountSelector();
  }
  if(document.readyState==='loading')document.addEventListener('DOMContentLoaded',mount);else mount();

  window.ConsoleSkin={
    get desk(){return desk;},
    get meterColors(){return BAR[desk];},
    get meterKind(){return DESKS[desk].meter;},
    setDesk,needle,masterNeedle,bar,knobSvg
  };
})();
