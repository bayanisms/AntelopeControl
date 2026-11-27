// Patchbay graph: draggable nodes joined by patch cables, in the style of Carla's canvas.
// Pure view. The model supplies nodes, edges and connect/disconnect; routing truth only
// comes back through the next mount(), so a wire is never drawn as patched until the device says so.
(function(){
  'use strict';
  const STORE='ac-patchbay-layout-v1';
  const NS='http://www.w3.org/2000/svg';
  const X0=40,Y0=40,GAP=22,LANE=120,HOLD=4000,LIMIT=50,MIN_S=.3,MAX_S=2;
  const esc=v=>String(v??'').replace(/[&<>"']/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
  const el=(tag,cls)=>{const n=document.createElement(tag);if(cls)n.className=cls;return n;};

  function readLayout(){
    try{const v=JSON.parse(localStorage.getItem(STORE)||'null');if(v&&typeof v==='object')return {pos:v.pos||{},fold:v.fold||{},view:v.view||null,stereo:Boolean(v.stereo)};}catch(_){}
    return {pos:{},fold:{},view:null,stereo:false};
  }
  function writeLayout(pb){
    clearTimeout(pb.saveTimer);pb.saveTimer=0;
    try{localStorage.setItem(STORE,JSON.stringify({pos:pb.pos,fold:pb.fold,view:pb.view,stereo:pb.stereo}));}catch(_){}
  }
  function saveLayout(pb){
    clearTimeout(pb.saveTimer);
    pb.saveTimer=setTimeout(()=>writeLayout(pb),200);
  }

  function create(host){
    host.innerHTML='';host.classList.add('pb-host');
    const root=el('div','pb');root.tabIndex=0;root.setAttribute('role','application');
    root.setAttribute('aria-label','Patchbay. Drag from an output jack to an input jack to patch; the Table view lists the same routes.');
    const world=el('div','pb-world'),layer=el('div','pb-nodes');
    const wires=document.createElementNS(NS,'svg');wires.setAttribute('class','pb-wires');wires.setAttribute('aria-hidden','true');
    const cables=document.createElementNS(NS,'g'),temp=document.createElementNS(NS,'path');
    temp.setAttribute('class','pb-temp');wires.append(cables,temp);
    world.append(wires,layer);
    const hud=el('div','pb-hud');
    hud.innerHTML='<button type="button" class="mini" data-pb="undo" title="Undo (⌘Z)" aria-label="Undo">↶</button><button type="button" class="mini" data-pb="redo" title="Redo (⇧⌘Z)" aria-label="Redo">↷</button><button type="button" class="mini" data-pb="stereo" aria-pressed="false" title="Patch the next jack pair too (hold ⌥ to flip for one drop)">Stereo</button><button type="button" class="mini" data-pb="out" title="Zoom out">−</button><span class="pb-zoom"></span><button type="button" class="mini" data-pb="in" title="Zoom in">+</button><button type="button" class="mini" data-pb="fit" title="Fit every module in view">Fit</button><button type="button" class="mini" data-pb="reset" title="Put every module back in its default place">Reset layout</button>';
    const hint=el('div','pb-hint');
    root.append(world,hud,hint);host.append(root);
    const saved=readLayout();
    // Undo history lives on the host, so switching to the table and back keeps it.
    const pb={host,root,world,layer,wires,cables,temp,hud,hint,model:null,next:null,nodesKey:'',edgesKey:'',
      pos:saved.pos,fold:saved.fold,view:saved.view,stereo:saved.stereo,def:{},size:{},anchor:{},color:{},defFold:{},portNode:{},pair:{},edges:[],sel:'',drag:null,stale:true,fitted:Boolean(saved.view),
      hist:host.__pbHistory||(host.__pbHistory={undo:[],redo:[],epoch:null})};
    // Writes still in flight live on the host too: re-showing the patchbay mid-write keeps
    // their placeholders, keeps undo locked until they land, and keeps them queued in order.
    const live=host.__pbLive||(host.__pbLive={pending:[],busy:0,queue:Promise.resolve()});
    Object.defineProperties(pb,{live:{value:live},pending:{get:()=>live.pending,set:v=>{live.pending=v;}},busy:{get:()=>live.busy,set:v=>{live.busy=v;}}});
    bind(pb);
    if(typeof ResizeObserver==='function'){pb.ro=new ResizeObserver(()=>{if(pb.stale&&measure(pb)){if(!pb.fitted)fit(pb,OPEN_S);route(pb);}});pb.ro.observe(root);}
    document.fonts?.ready?.then(()=>{if(measure(pb))route(pb);});
    return pb;
  }

  /* ---------- view transform ---------- */
  function applyView(pb){
    const v=pb.view||(pb.view={x:20,y:20,s:1});
    pb.world.style.transform=`translate(${v.x}px,${v.y}px) scale(${v.s})`;
    pb.root.style.backgroundPosition=`${v.x}px ${v.y}px`;
    pb.root.style.backgroundSize=`${24*v.s}px ${24*v.s}px`;
    pb.hud.querySelector('.pb-zoom').textContent=`${Math.round(v.s*100)}%`;
  }
  function zoomAt(pb,factor,cx,cy){
    const v=pb.view,s=Math.min(MAX_S,Math.max(MIN_S,v.s*factor));
    v.x=cx-(cx-v.x)*s/v.s;v.y=cy-(cy-v.y)*s/v.s;v.s=s;
    applyView(pb);saveLayout(pb);
  }
  // Opening views never shrink below 100%, so every control keeps its full 24px target;
  // the Fit button and the 0 key still zoom out to show the whole graph.
  const OPEN_S=1;
  function fit(pb,floor=.45){
    const ids=Object.keys(pb.size);if(!ids.length||!pb.root.offsetWidth)return;
    let x0=Infinity,y0=Infinity,x1=-Infinity,y1=-Infinity;
    for(const id of ids){const p=at(pb,id),s=pb.size[id];x0=Math.min(x0,p.x);y0=Math.min(y0,p.y);x1=Math.max(x1,p.x+s.w);y1=Math.max(y1,p.y+s.h);}
    const vw=pb.root.clientWidth,vh=pb.root.clientHeight,pad=40;
    const s=Math.min(1.1,Math.max(floor,Math.min((vw-pad*2)/(x1-x0),(vh-pad*2)/(y1-y0))));
    pb.view={s,x:Math.max(pad,(vw-(x1-x0)*s)/2)-x0*s,y:((y1-y0)*s<vh-pad*2?(vh-(y1-y0)*s)/2:pad)-y0*s};
    pb.fitted=true;applyView(pb);saveLayout(pb);
  }
  const toWorld=(pb,e)=>{const r=pb.root.getBoundingClientRect(),v=pb.view;return {x:(e.clientX-r.left-v.x)/v.s,y:(e.clientY-r.top-v.y)/v.s};};
  const at=(pb,id)=>pb.pos[id]||pb.def[id]||{x:X0,y:Y0};

  /* ---------- nodes ---------- */
  function portHtml(port,side){
    return `<div class="pb-port pb-${side}${port.disabled?' off':''}" data-port="${esc(port.id)}" title="${esc(port.title||port.label)}${port.disabled?' · unavailable':''}"><span class="pb-jack"></span><span class="pb-lbl">${esc(port.label)}</span></div>`;
  }
  // A node may ask to start folded (big mixer buses); the user's own fold choice wins once made.
  const folded=(pb,id)=>id in pb.fold?Boolean(pb.fold[id]):Boolean(pb.defFold[id]);
  function buildNodes(pb){
    pb.color={};pb.defFold={};
    pb.layer.innerHTML=pb.model.nodes.map(n=>{
      pb.color[n.id]=n.color||'#b9b2a2';pb.defFold[n.id]=Boolean(n.folded);
      // Bulk unplug per side; hidden until that side has a cable, armed by a first click.
      const clear=side=>pb.model.clear&&(side==='in'?n.inputs:n.outputs).length?`<button type="button" class="pb-clear" data-pb="clear" data-side="${side}" title="Unplug every cable ${side==='in'?'into':'from'} ${esc(n.title)}" aria-label="Unplug all ${side==='in'?'inputs of':'outputs of'} ${esc(n.title)}">✕ ${side}</button>`:'';
      const fold=(n.inputs.length+n.outputs.length)>2?`<button type="button" class="pb-fold" data-pb="fold" title="Show only patched jacks" aria-label="Fold ${esc(n.title)}"></button>`:'';
      return `<div class="pb-node pb-k-${esc(n.kind)}${folded(pb,n.id)?' pb-folded':''}" data-node="${esc(n.id)}" style="--cable:${esc(pb.color[n.id])}">`
        +`<div class="pb-head"><span class="pb-title">${esc(n.title)}</span>${n.subtitle?`<span class="pb-sub">${esc(n.subtitle)}</span>`:''}<span class="pb-gap"></span>${clear('in')}${clear('out')}${fold}</div>`
        +(n.body?`<div class="pb-body">${n.body}</div>`:'')
        +`<div class="pb-ports"><div class="pb-col pb-ins">${n.inputs.map(p=>portHtml(p,'in')).join('')}</div><div class="pb-col pb-outs">${n.outputs.map(p=>portHtml(p,'out')).join('')}</div></div></div>`;
    }).join('');
    pb.portEl={};pb.portNode={};
    for(const port of pb.layer.querySelectorAll('.pb-port')){pb.portEl[port.dataset.port]=port;pb.portNode[port.dataset.port]=port.closest('.pb-node').dataset.node;}
    // Stereo partner: the jack below on the same side of the same module.
    pb.pair={};
    for(const col of pb.layer.querySelectorAll('.pb-col')){const ids=[...col.children].map(p=>p.dataset.port);ids.forEach((id,i)=>{if(ids[i+1])pb.pair[id]=ids[i+1];});}
  }
  // Port offsets are cached per build; nodes move by transform, so a drag never forces layout.
  function measure(pb){
    if(!pb.model||!pb.root.offsetWidth){pb.stale=true;return false;}
    pb.stale=false;pb.size={};pb.anchor={};
    for(const node of pb.layer.children){
      const id=node.dataset.node;pb.size[id]={w:node.offsetWidth,h:node.offsetHeight};
      for(const port of node.querySelectorAll('.pb-port')){
        const shown=port.offsetHeight>0;
        pb.anchor[port.dataset.port]={node:id,out:port.classList.contains('pb-out'),dy:shown?port.offsetTop+port.offsetHeight/2:14};
      }
    }
    // Default places: columns left to right, modules stacked in model order.
    const cols=[];
    for(const n of pb.model.nodes)(cols[n.col||0]??=[]).push(n);
    let x=X0;pb.def={};
    for(const col of cols){
      if(!col)continue;
      let y=Y0,w=0;
      for(const n of col){const s=pb.size[n.id];pb.def[n.id]={x,y};y+=s.h+GAP;w=Math.max(w,s.w);}
      x+=w+LANE;
    }
    for(const node of pb.layer.children){const p=at(pb,node.dataset.node);node.style.transform=`translate(${p.x}px,${p.y}px)`;}
    return true;
  }

  /* ---------- cables ---------- */
  const keyOf=e=>`${e.from}>${e.to}`;
  function point(pb,portId){
    const a=pb.anchor[portId];if(!a)return null;
    const p=at(pb,a.node);
    return {x:p.x+(a.out?pb.size[a.node].w:0),y:p.y+a.dy};
  }
  // Horizontal bezier with a little gravity, so long runs hang like a real patch lead.
  function cablePath(a,b){
    const dx=Math.max(40,Math.abs(b.x-a.x)*.5),sag=Math.min(70,Math.hypot(b.x-a.x,b.y-a.y)*.12);
    return `M${a.x.toFixed(1)} ${a.y.toFixed(1)}C${(a.x+dx).toFixed(1)} ${(a.y+sag).toFixed(1)} ${(b.x-dx).toFixed(1)} ${(b.y+sag).toFixed(1)} ${b.x.toFixed(1)} ${b.y.toFixed(1)}`;
  }
  function renderEdges(pb){
    const now=Date.now();
    pb.pending=pb.pending.filter(p=>p.until>now);
    const list=pb.model.edges.map(e=>({from:e.from,to:e.to,state:pb.pending.some(p=>p.to===e.to&&(p.kind==='remove'||p.from!==e.from))?'leaving':''}));
    for(const p of pb.pending)if(p.kind==='add'&&!list.some(e=>e.from===p.from&&e.to===p.to))list.push({from:p.from,to:p.to,state:'pending'});
    pb.edges=list;
    pb.cables.innerHTML=list.map((e,i)=>`<g class="pb-edge ${e.state}${keyOf(e)===pb.sel?' sel':''}" data-i="${i}"><path class="pb-shadow"/><path class="pb-cable"/><path class="pb-hit"/></g>`).join('');
    // Colour by the source module; anchors may still be from the previous build here.
    const tint=id=>pb.color[pb.portNode[id]]||'#b9b2a2';
    list.forEach((e,i)=>pb.cables.children[i].style.setProperty('--cable',tint(e.from)));
    const plugged={};
    for(const e of list)if(e.state!=='leaving'){plugged[e.from]=tint(e.from);plugged[e.to]=tint(e.from);}
    const live=new Set(list.filter(e=>e.state==='').flatMap(e=>[`${pb.portNode[e.from]}:out`,`${pb.portNode[e.to]}:in`]));
    for(const node of pb.layer.children)for(const side of ['in','out'])node.classList.toggle(`pb-has-${side}`,live.has(`${node.dataset.node}:${side}`));
    for(const [id,port] of Object.entries(pb.portEl)){
      const on=Boolean(plugged[id]);port.classList.toggle('on',on);
      if(on)port.style.setProperty('--plug',plugged[id]||'#b9b2a2');else port.style.removeProperty('--plug');
    }
    if(measure(pb))route(pb);
  }
  function route(pb){
    if(pb.stale)return;
    let x0=Infinity,y0=Infinity,x1=-Infinity,y1=-Infinity;
    for(const [id,s] of Object.entries(pb.size)){const p=at(pb,id);x0=Math.min(x0,p.x);y0=Math.min(y0,p.y);x1=Math.max(x1,p.x+s.w);y1=Math.max(y1,p.y+s.h);}
    const d=pb.drag;
    if(d?.kind==='wire'&&d.moved){x0=Math.min(x0,d.x);y0=Math.min(y0,d.y);x1=Math.max(x1,d.x);y1=Math.max(y1,d.y);}
    if(!Number.isFinite(x0))return;
    x0-=200;y0-=200;x1+=200;y1+=200;
    const svg=pb.wires;
    svg.style.left=`${x0}px`;svg.style.top=`${y0}px`;svg.style.width=`${x1-x0}px`;svg.style.height=`${y1-y0}px`;
    svg.setAttribute('viewBox',`${x0} ${y0} ${x1-x0} ${y1-y0}`);
    pb.edges.forEach((e,i)=>{
      const a=point(pb,e.from),b=point(pb,e.to),g=pb.cables.children[i];
      if(!a||!b){g.style.display='none';return;}
      const path=cablePath(a,b);for(const p of g.children)p.setAttribute('d',path);
    });
    if(d?.kind==='wire'&&d.moved){
      const fixed=point(pb,d.fixed),loose={x:d.x,y:d.y};
      pb.temp.setAttribute('d',d.fixedOut?cablePath(fixed,loose):cablePath(loose,fixed));
      pb.temp.style.setProperty('--cable',pb.color[pb.anchor[d.fixed]?.node]||'#b9b2a2');
    }else pb.temp.removeAttribute('d');
  }
  function highlight(pb,node,port){
    const any=Boolean(node||port);
    pb.root.classList.toggle('hovering',any);
    pb.edges.forEach((e,i)=>{
      const g=pb.cables.children[i];if(!g)return;
      const hit=port?(e.from===port||e.to===port):node?(pb.anchor[e.from]?.node===node||pb.anchor[e.to]?.node===node):false;
      g.classList.toggle('hl',hit);
    });
  }

  /* ---------- patching ---------- */
  // Where an input is patched from right now, counting writes still in flight.
  function sourceOf(pb,to){
    const now=Date.now();
    for(let i=pb.pending.length-1;i>=0;i--){const p=pb.pending[i];if(p.to===to&&p.until>now)return p.kind==='add'?p.from:null;}
    return pb.model.edges.find(e=>e.to===to)?.from||null;
  }
  // [input, source|null] pairs in order (a later one for the same input wins) → the writes that get there.
  // Removes go first, so a move never passes through a loop or a doubled route.
  function plan(pb,changes){
    const want=new Map();for(const [to,from] of changes)want.set(to,from);
    const ops=[];
    for(const [to,from] of want){const now=sourceOf(pb,to);if(now!==from)ops.push(from?{kind:'add',from,to}:{kind:'remove',from:now,to});}
    return ops.sort((a,b)=>(a.kind==='add')-(b.kind==='add'));
  }
  // The next output and input jack pair for a stereo patch, if both exist and the model takes it.
  function partner(pb,out,inp){
    const po=pb.pair[out],pi=pb.pair[inp];
    if(!po||!pi||pb.portEl[po]?.classList.contains('off')||pb.portEl[pi]?.classList.contains('off'))return null;
    return !pb.model.allows||pb.model.allows(po,pi)?[po,pi]:null;
  }
  // Writes run in order and stop at the first refusal; only what landed goes into the undo history.
  function commit(pb,ops,opts={}){
    if(!ops.length)return;
    const model=pb.model,epoch=pb.hist.epoch,before=new Map(ops.map(op=>[op.to,sourceOf(pb,op.to)]));
    for(const op of ops){op.until=Infinity;pb.pending.push(op);}
    pb.busy++;renderEdges(pb);syncHud(pb);
    // Batches run one at a time in the order they were made, so the device and the undo
    // history both follow what the user did, not which write happened to finish first.
    pb.live.queue=pb.live.queue.then(async()=>{
      const done=[];
      try{
        if(opts.what&&model.clear&&ops.every(op=>op.kind==='remove')){
          try{const ids=await model.clear(ops.map(op=>op.to),opts.what),got=Array.isArray(ids)?new Set(ids):null;done.push(...ops.filter(op=>!got||got.has(op.to)));}catch(_){} // The model logs why.
        }else for(const op of ops){
          try{await(op.kind==='add'?model.connect(op.from,op.to):model.disconnect(op.to));done.push(op);}
          catch(_){break;} // The model logs why.
        }
        // A stereo patch lands whole: if a side is refused, put back the cables that went in.
        if(opts.pair&&done.length<ops.length){
          for(const op of done.splice(0).reverse()){
            const was=before.get(op.to);
            try{await(was?model.connect(was,op.to):model.disconnect(op.to));}catch(_){done.unshift(op);}
          }
          note(view(pb),done.length?'Stereo patch refused on one side · some cables could not be restored':'Stereo patch refused on one side · nothing changed');
        }
      }finally{
        for(const op of done)op.until=Date.now()+HOLD;
        pb.pending=pb.pending.filter(p=>!ops.includes(p)||done.includes(p));
        if(pb.hist.epoch===epoch)record(pb,before,done,opts);
        pb.busy--;
        const shown=()=>{const v=view(pb);if(v.model&&!v.drag)renderEdges(v);};
        setTimeout(shown,HOLD+50);
        shown();syncHud(view(pb));
      }
    }).catch(e=>console.error('patchbay write',e));
  }
  // The patchbay showing now; a batch may finish after the view was rebuilt.
  const view=pb=>pb.host.__patchbay||pb;
  function record(pb,before,done,opts){
    const h=pb.hist,after=new Map(done.map(op=>[op.to,op.kind==='add'?op.from:null]));
    const changes=[...after].filter(([to,v])=>before.get(to)!==v).map(([to,v])=>({to,before:before.get(to),after:v}));
    // A replay that only partly landed leaves the rest where it was.
    if(opts.step){const rest=opts.step.changes.filter(c=>!after.has(c.to));if(rest.length)h[opts.replay].push({label:opts.step.label,changes:rest});}
    if(!changes.length)return;
    const step={label:opts.label||'patch',changes};
    if(opts.replay==='undo')h.redo.push(step);
    else{h.undo.push(step);if(h.undo.length>LIMIT)h.undo.shift();if(!opts.replay)h.redo.length=0;}
  }
  // Undo and redo are the same move: put every input in the step back to its other side.
  function replay(pb,which){
    const h=pb.hist,stack=h[which];
    if(!pb.model?.editable||pb.busy||pb.drag||!stack.length||!pb.root.isConnected)return;
    const step=stack.pop();
    if(step.changes.some(c=>sourceOf(pb,c.to)!==c.after)){
      h.undo.length=0;h.redo.length=0;
      note(pb,'Routing changed outside the patchbay · undo history cleared');syncHud(pb);return;
    }
    const ops=plan(pb,step.changes.map(c=>[c.to,c.before])),n=ops.length;
    pb.sel='';
    commit(pb,ops,{replay:which,step,label:step.label,what:n>1&&`${which==='undo'?'Undo':'Redo'} ${step.label}: ${n} routes unplugged`});
  }
  function note(pb,text){
    clearTimeout(pb.noteTimer);pb.noteUntil=Date.now()+5000;pb.hint.textContent=text;
    pb.noteTimer=setTimeout(()=>{pb.noteUntil=0;pb.hint.textContent=pb.model?.hint||'';},5000);
  }
  function syncHud(pb){
    const idle=pb.model?.editable&&!pb.busy;
    for(const which of ['undo','redo']){
      const b=pb.hud.querySelector(`[data-pb="${which}"]`),top=pb.hist[which].at(-1),verb=which==='undo'?'Undo':'Redo';
      b.disabled=!idle||!top;
      b.title=top?`${verb} ${top.label} (${which==='undo'?'⌘Z':'⇧⌘Z'})`:`Nothing to ${which}`;
    }
    const st=pb.hud.querySelector('[data-pb="stereo"]');
    st.classList.toggle('on',Boolean(pb.stereo));st.setAttribute('aria-pressed',String(Boolean(pb.stereo)));
  }
  // The cable's stereo mate is the one joining the next jack on both ends.
  const mateOf=(pb,from,to)=>pb.edges.find(x=>!x.state&&x.to===pb.pair[to]&&x.from===pb.pair[from]);
  function unplug(pb,edge,flip){
    if(!pb.model.editable||!edge||edge.state)return;
    const mate=pb.stereo!==Boolean(flip)&&mateOf(pb,edge.from,edge.to);
    pb.sel='';commit(pb,plan(pb,mate?[[edge.to,null],[mate.to,null]]:[[edge.to,null]]),{label:mate?'stereo unplug':'unplug'});
  }
  // One bulk write per bank; the cables fade while it runs and come back if the model refuses.
  function clearAll(pb,node,side){
    const model=pb.model;
    if(!model.editable||!model.clear)return;
    const edges=pb.edges.filter(e=>e.state===''&&pb.portNode[side==='out'?e.from:e.to]===node);
    if(!edges.length)return;
    const title=model.nodes.find(n=>n.id===node)?.title||node;
    pb.sel='';
    commit(pb,plan(pb,edges.map(e=>[e.to,null])),{label:`clear ${title} ${side==='out'?'outputs':'inputs'}`,
      what:`Patch cleared: ${edges.length} route${edges.length===1?'':'s'} ${side==='out'?'from':'into'} ${title}`});
  }
  function portAt(pb,e){
    const port=document.elementFromPoint(e.clientX,e.clientY)?.closest?.('.pb-port');
    return port&&pb.root.contains(port)?port:null;
  }
  function validTarget(pb,d,port){
    if(!port||port.classList.contains('off'))return false;
    const id=port.dataset.port,a=pb.anchor[id];
    if(!a||a.out===d.fixedOut||a.node===pb.anchor[d.fixed]?.node)return false;
    if(d.lift&&id===d.lift)return false;
    return !pb.model.allows||pb.model.allows(d.fixedOut?d.fixed:id,d.fixedOut?id:d.fixed);
  }

  /* ---------- input ---------- */
  function bind(pb){
    const {root}=pb;
    root.addEventListener('pointerdown',e=>{
      if(e.button!==0||pb.drag)return;
      if(e.target.closest('.pb-hud'))return;
      const hit=e.target.closest('.pb-hit'),port=e.target.closest('.pb-port'),node=e.target.closest('.pb-node');
      root.focus({preventScroll:true});
      if(hit){
        const edge=pb.edges[Number(hit.parentNode.dataset.i)];
        pb.sel=edge?keyOf(edge):'';
        for(const g of pb.cables.children)g.classList.toggle('sel',g===hit.parentNode);
        return;
      }
      if(port){
        if(!pb.model.editable||port.classList.contains('off'))return;
        const id=port.dataset.port,out=port.classList.contains('pb-out');
        // A cable still waiting for the device can't be picked up: it isn't patched yet.
        if(!out&&pb.edges.some(edge=>edge.to===id&&edge.state==='pending'))return;
        const plugged=!out&&pb.edges.find(edge=>edge.to===id&&edge.state==='');
        // A patched input picks its cable up; anything else starts a new one.
        pb.drag=plugged?{kind:'wire',fixed:plugged.from,fixedOut:true,lift:id,sx:e.clientX,sy:e.clientY}:{kind:'wire',fixed:id,fixedOut:out,lift:null,sx:e.clientX,sy:e.clientY};
      }else if(node&&!e.target.closest('button,input,select,a,.pb-body [onclick]')){
        const id=node.dataset.node,p=at(pb,id);
        pb.drag={kind:'node',id,el:node,sx:e.clientX,sy:e.clientY,nx:p.x,ny:p.y};
        node.classList.add('lift');
      }else if(!node){
        pb.sel='';for(const g of pb.cables.children)g.classList.remove('sel');
        pb.drag={kind:'pan',sx:e.clientX,sy:e.clientY,vx:pb.view.x,vy:pb.view.y};
        root.classList.add('panning');
      }else return;
      root.setPointerCapture?.(e.pointerId);
      e.preventDefault();
    });
    root.addEventListener('pointermove',e=>{
      const d=pb.drag;
      if(!d){
        const port=e.target.closest?.('.pb-port'),node=e.target.closest?.('.pb-node');
        const key=port?`p${port.dataset.port}`:node?`n${node.dataset.node}`:'';
        if(key!==pb.hoverKey){pb.hoverKey=key;highlight(pb,port?null:node?.dataset.node,port?.dataset.port);}
        return;
      }
      const mx=e.clientX-d.sx,my=e.clientY-d.sy;
      if(!d.moved&&Math.hypot(mx,my)<4)return;
      d.moved=true;
      if(d.kind==='pan'){pb.view.x=d.vx+mx;pb.view.y=d.vy+my;applyView(pb);return;}
      if(d.kind==='node'){
        pb.pos[d.id]={x:Math.round(d.nx+mx/pb.view.s),y:Math.round(d.ny+my/pb.view.s)};
        d.el.style.transform=`translate(${pb.pos[d.id].x}px,${pb.pos[d.id].y}px)`;
        route(pb);return;
      }
      const w=toWorld(pb,e);d.x=w.x;d.y=w.y;
      if(d.lift&&!d.lifted){d.lifted=true;pb.cables.children[pb.edges.findIndex(edge=>edge.to===d.lift&&edge.from===d.fixed)]?.classList.add('lifted');}
      const target=portAt(pb,e),ok=validTarget(pb,d,target)?target:null;
      // Stereo lights the partner jack too; a lifted cable only brings its mate if it has one.
      let mate=null;
      if(ok&&pb.stereo!==e.altKey&&(!d.lift||mateOf(pb,d.fixed,d.lift))){
        const id=ok.dataset.port,two=d.fixedOut?partner(pb,d.fixed,id):partner(pb,id,d.fixed);
        mate=two?pb.portEl[two[d.fixedOut?1:0]]:null;
      }
      if(ok!==d.target||mate!==d.mate){
        for(const p of [d.target,d.mate])p?.classList.remove('target');
        for(const p of [ok,mate])p?.classList.add('target');
        d.target=ok;d.mate=mate;
      }
      route(pb);
    });
    const finish=(e,cancel)=>{
      const d=pb.drag;if(!d)return;
      pb.drag=null;root.classList.remove('panning');
      root.releasePointerCapture?.(e.pointerId);
      if(d.kind==='pan'){if(d.moved)saveLayout(pb);}
      else if(d.kind==='node'){d.el.classList.remove('lift');if(d.moved)saveLayout(pb);}
      else{
        for(const p of [d.target,d.mate])p?.classList.remove('target');
        for(const g of pb.cables.querySelectorAll('.lifted'))g.classList.remove('lifted');
        const to=!cancel&&d.moved&&d.target?.dataset.port;
        // A lifted cable dropped back on its own jack stays patched.
        const home=d.lift&&!cancel&&portAt(pb,e)?.dataset.port===d.lift;
        if(!cancel&&d.moved&&!home){
          const out=d.fixedOut?d.fixed:to,inp=d.fixedOut?to:d.fixed,stereo=pb.stereo!==Boolean(e.altKey);
          if(d.lift){
            // Pulled or moved; in stereo its mate follows, one jack along.
            const mate=stereo&&mateOf(pb,d.fixed,d.lift),moved=mate&&to?partner(pb,d.fixed,to):null;
            const changes=[[d.lift,null]];
            if(mate&&(!to||moved))changes.push([mate.to,null]);
            if(to)changes.push([to,d.fixed]);
            if(moved)changes.push([moved[1],moved[0]]);
            commit(pb,plan(pb,changes),{label:`${mate&&(!to||moved)?'stereo ':''}${to?'move':'unplug'}`,pair:Boolean(mate&&(!to||moved))});
          }else if(to){
            const pair=stereo?partner(pb,out,inp):null;
            commit(pb,plan(pb,pair?[[inp,out],[pair[1],pair[0]]]:[[inp,out]]),{label:pair?'stereo patch':'patch',pair:Boolean(pair)});
          }
        }
      }
      if(pb.next){const m=pb.next;pb.next=null;apply(pb,m);}else route(pb);
    };
    root.addEventListener('pointerup',e=>finish(e,false));
    root.addEventListener('pointercancel',e=>finish(e,true));
    root.addEventListener('lostpointercapture',e=>{if(pb.drag)finish(e,true);});
    root.addEventListener('pointerleave',()=>{if(!pb.drag&&pb.hoverKey){pb.hoverKey='';highlight(pb);}});
    root.addEventListener('dblclick',e=>{
      const hit=e.target.closest('.pb-hit');
      if(hit)unplug(pb,pb.edges[Number(hit.parentNode.dataset.i)],e.altKey);
    });
    // Trackpad scroll pans; pinch (ctrl) or cmd-scroll zooms around the pointer.
    root.addEventListener('wheel',e=>{
      if(e.target.closest('.pb-hud'))return;
      e.preventDefault();
      const r=root.getBoundingClientRect();
      if(e.ctrlKey||e.metaKey)zoomAt(pb,Math.exp(-e.deltaY*(e.deltaMode===1?.05:.0025)),e.clientX-r.left,e.clientY-r.top);
      else{const k=e.deltaMode===1?16:1;pb.view.x-=e.deltaX*k;pb.view.y-=e.deltaY*k;applyView(pb);saveLayout(pb);}
    },{passive:false});
    root.addEventListener('keydown',e=>{
      if(e.target!==root)return;
      const mod=e.metaKey||e.ctrlKey,k=e.key.toLowerCase();
      if(mod&&k==='z'){e.preventDefault();replay(pb,e.shiftKey?'redo':'undo');}
      else if(mod&&k==='y'){e.preventDefault();replay(pb,'redo');}
      else if((e.key==='Delete'||e.key==='Backspace')&&pb.sel){e.preventDefault();unplug(pb,pb.edges.find(edge=>keyOf(edge)===pb.sel),e.altKey);}
      else if(e.key==='Escape'){pb.sel='';for(const g of pb.cables.children)g.classList.remove('sel');}
      else if(e.key==='+'||e.key==='='){zoomAt(pb,1.2,root.clientWidth/2,root.clientHeight/2);}
      else if(e.key==='-'){zoomAt(pb,1/1.2,root.clientWidth/2,root.clientHeight/2);}
      else if(e.key==='0'){fit(pb);}
    });
    root.addEventListener('click',e=>{
      const b=e.target.closest('[data-pb]');if(!b)return;
      const act=b.dataset.pb;
      if(act==='fold'){
        const id=b.closest('.pb-node').dataset.node,now=!folded(pb,id);
        if(now===Boolean(pb.defFold[id]))delete pb.fold[id];else pb.fold[id]=now;
        b.closest('.pb-node').classList.toggle('pb-folded',now);
        saveLayout(pb);if(measure(pb))route(pb);
      }else if(act==='clear'){
        // First click arms, a second within three seconds unplugs; a stray click never wipes a module.
        if(!b.classList.contains('armed')){
          for(const other of pb.layer.querySelectorAll('.pb-clear.armed'))other.classList.remove('armed');
          b.classList.add('armed');clearTimeout(pb.armTimer);pb.armTimer=setTimeout(()=>b.classList.remove('armed'),3000);return;
        }
        b.classList.remove('armed');clearTimeout(pb.armTimer);
        clearAll(pb,b.closest('.pb-node').dataset.node,b.dataset.side);
      }else if(act==='undo'||act==='redo')replay(pb,act);
      else if(act==='stereo'){pb.stereo=!pb.stereo;saveLayout(pb);syncHud(pb);}
      else if(act==='in')zoomAt(pb,1.2,root.clientWidth/2,root.clientHeight/2);
      else if(act==='out')zoomAt(pb,1/1.2,root.clientWidth/2,root.clientHeight/2);
      else if(act==='fit')fit(pb);
      else if(act==='reset'){
        pb.pos={};pb.fold={};
        for(const n of pb.layer.children)n.classList.toggle('pb-folded',Boolean(pb.defFold[n.dataset.node]));
        if(measure(pb)){fit(pb,OPEN_S);route(pb);}
      }
    });
  }

  function apply(pb,model){
    pb.model=model;
    pb.root.classList.toggle('pb-readonly',!model.editable);
    if(!(pb.noteUntil>Date.now()))pb.hint.textContent=model.hint||'';
    // A new device session (or the browser preview) starts a fresh history.
    if(model.epoch!==pb.hist.epoch){pb.hist.undo.length=0;pb.hist.redo.length=0;pb.hist.epoch=model.epoch;}
    const nodesKey=JSON.stringify(model.nodes);
    let rebuilt=false;
    if(nodesKey!==pb.nodesKey){pb.nodesKey=nodesKey;buildNodes(pb);rebuilt=true;}
    const edgesKey=JSON.stringify(model.edges);
    if(rebuilt||edgesKey!==pb.edgesKey){
      pb.edgesKey=edgesKey;
      // Device truth arrived: drop the dashed placeholders it settles.
      pb.pending=pb.pending.filter(p=>p.kind==='add'?!model.edges.some(e=>e.from===p.from&&e.to===p.to):model.edges.some(e=>e.from===p.from&&e.to===p.to));
      renderEdges(pb);
      if(!pb.fitted&&!pb.stale)fit(pb,OPEN_S);
    }
    applyView(pb);syncHud(pb);
  }

  function mount(host,model){
    let pb=host.__patchbay;
    if(!pb||!host.contains(pb.root)){pb?.ro?.disconnect();pb=host.__patchbay=create(host);}
    if(pb.drag){pb.next=model;return;}
    apply(pb,model);
  }
  function unmount(host){
    const pb=host.__patchbay;if(!pb)return;
    if(pb.saveTimer)writeLayout(pb); // A move made just before switching views must survive the remount.
    pb.ro?.disconnect();clearTimeout(pb.noteTimer);clearTimeout(pb.armTimer);
    host.__patchbay=null;host.classList.remove('pb-host');host.innerHTML='';
  }
  window.Patchbay=Object.freeze({mount,unmount});
})();
