/* Discrete4 stock mixer widget ranges and attenuation direction. The fader travel has 92 stops: 0..-90 dB, then -inf (raw 96) at the very bottom. */
(function(root){
 'use strict';
 const OFF=96,limits={level:[0,90],pan:[2,62]},valid=(v,[lo,hi])=>Number.isInteger(v)&&v>=lo&&v<=hi,validLevel=v=>v===OFF||valid(v,limits.level);
 const norm=v=>{if(!Number.isFinite(v)||v<0||v>1)throw Error('Mixer position must be 0..1');return v;};
 const api={limits,OFF,validLevel,levelPosition:raw=>Number(raw)===OFF?0:Math.max(0,Math.min(1,1-Number(raw)/91)),levelRaw:n=>{const step=Math.round((1-norm(n))*91);return step>90?OFF:step;},levelLabel:raw=>raw===OFF?'-∞ dB':valid(raw,limits.level)?`${-raw} dB`:`RAW ${raw}`,panPosition:raw=>Math.max(0,Math.min(1,(Number(raw)-2)/60)),panRaw:n=>Math.round(2+norm(n)*60),panLabel:raw=>valid(raw,limits.pan)?(raw===32?'C':raw<32?`L${32-raw}`:`R${raw-32}`):`RAW ${raw}`};
 if(typeof module==='object')module.exports=api;else root.MixerControls=api;
})(typeof window==='object'?window:globalThis);
