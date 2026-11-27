/* Driver applicability only. This module has no transport or write capability. */
(function(root,factory){const api=factory(typeof module==='object'?require('./driver-settings-catalog.js'):root.DriverSettingsCatalog);if(typeof module==='object')module.exports=api;else root.DriverSettings=api;})(typeof window==='object'?window:globalThis,function(catalog){
 'use strict';
 const unknown=Object.freeze({connection:null,thunderboltEnabled:false,message:'Connection details unavailable.'});
 function fromSnapshot(snapshot){
  const epoch=snapshot?.device_epoch,device=snapshot?.device;
  if(typeof epoch!=='string'||!/^\d{1,20}$/.test(epoch)||epoch[0]==='0'||BigInt(epoch)>18446744073709551615n
   ||device?.connected!==true||device.control_connection!=='usb_hid'
   ||snapshot.read_hydration?.fixture_origin!=null
   ||!['read_only','device_control','live_write'].includes(snapshot.transport_mode)
   ||typeof device.serial!=='string'||!/^[0-9]{1,32}$/.test(device.serial))return unknown;
  return Object.freeze({connection:'USB',thunderboltEnabled:false,message:'Connected over USB. Thunderbolt latency modes require a Thunderbolt connection.'});
 }
 return Object.freeze({catalog,fromSnapshot,unknown});
});
