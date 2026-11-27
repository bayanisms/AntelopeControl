/* Typed UI-to-daemon contract. No arbitrary request names or raw packets. */
(function(root){
  'use strict';
  const fields = {
    set_power:['set_power',{enabled:'enabled'}],
    set_monitor_trim:['set_monitor_trim',{attenuation_db:'attenuationDb'}],
    set_oscillator:['set_oscillator',{freq_left:'freqLeft',freq_right:'freqRight',level:'level',mute_left:'muteLeft',mute_right:'muteRight'}],
    edit_afx_rack:['edit_afx_rack',{strip:'strip',expected:'expected',edit:'edit'}],
    set_afx_bypass:['set_afx_bypass',{type_id:'typeId',inst_id:'instId',bypassed:'bypassed'}],
    set_stereo_link:['set_stereo_link',{family:'family',record:'record',linked:'linked'}],
    set_cabinet_conf:['set_cabinet_conf',{inst_id:'instId',values:'values'}],
    set_afx_conf:['set_afx_conf',{plugin:'plugin',inst_id:'instId',values:'values'}],
    set_pre_gain:['set_pre_gain',{channel:'id',gain_raw:'gain'}],
    set_pre_phantom:['set_pre_phantom',{channel:'id',enabled:'phantom'}],
    set_pre_phase:['set_pre_phase',{channel:'id',inverted:'inverted'}],
    set_pre_type:['set_pre_type',{channel:'id',pre_type:'typ'}],
    set_adat_gain:['set_adat_gain',{channel:'id',gain_raw:'gainRaw'}],
    set_spdif_gain:['set_spdif_gain',{channel:'id',gain_raw:'gainRaw'}],
    set_mixer:['set_mixer',{mixer:'mixer',channel:'channel',level:'level',pan:'pan',muted:'muted',soloed:'soloed'}],
    edit_mixer:['edit_mixer',{mixer:'mixer',channel:'channel',changes:'changes'}],
    set_volume:['set_volume',{output:'id',volume:'vol'}],
    set_output_mute:['set_output_mute',{output:'id',muted:'muted'}],
    set_output_dim:['set_output_dim',{output:'id',dimmed:'dimmed'}],
    set_samp_rate:['set_sample_rate',{index:'idx'}],
    set_sync_source:['set_sync_source',{index:'src'}],
    set_brightness:['set_brightness',{value:'val'}],
    set_line_out_trim:['set_line_out_trim',{control:'control',levels_centi_db:'levelsCentiDb'}],
    set_meter_source:['set_meter_source',{bank:'bank',source:'source'}],
    set_mic_emulation:['set_mic_emulation',{preamp:'preamp',target:'target',model:'emuModel',channel_swap:'chSwap',pattern:'pattern'}],
    set_spdif_src:['set_spdif_src',{src:'src'}],
    set_monitor_out:['set_monitor_out',{out:'out'}],
    set_panning_law:['set_panning_law',{panning:'panning'}],
    set_reverb_config:['set_reverb_config',{mixer_id:'mixerId',room_size:'roomSize',color:'color',predelay:'predelay',density:'density',early_ref_gain:'earlyRefGain',late_ref_delay:'lateRefDelay',richness:'richness',reverb_time:'reverbTime',reverb_level:'reverbLevel',on:'on'}],
    set_reverb_return:['set_reverb_return',{mixer_id:'mixerId',level:'level',muted:'muted'}],
    set_reverb_send:['set_reverb_send',{mixer_id:'mixerId',channel:'channel',level:'level',pan:'pan',muted:'muted',soloed:'soloed'}],
    set_routing_bank:['set_routing',{bank_idx:'bank',assignments:'configs'}],
    edit_routing:['edit_routing',{bank_idx:'bank',changes:'changes'}],
  };
  function fromCommand(name,args){
    if(!Object.hasOwn(fields,name)) throw new Error(`Unsupported device control: ${name}`);
    const [type,mapping]=fields[name],intent={type};
    for(const [field,arg] of Object.entries(mapping)) {
      if(!Object.hasOwn(args,arg)) throw new Error(`Missing ${name}.${arg}`);
      intent[field]=args[arg];
    }
    return intent;
  }
  root.ControlIntents=Object.freeze({fromCommand,commands:Object.freeze(Object.keys(fields))});
  if(typeof module==='object') module.exports=root.ControlIntents;
})(typeof window==='object'?window:globalThis);
