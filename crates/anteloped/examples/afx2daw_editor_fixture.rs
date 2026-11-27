//! Pure editor/native-field fixture. Never starts a daemon, GUI or device I/O.
use anteloped::{
    afx2daw_channels::settings,
    afx2daw_host::{
        editor::{Editor, Snapshot},
        raster::Rasterizer,
    },
};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, path::PathBuf, time::Duration};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os(ac_device::LIVE_HID_ENV).is_some() {
        return Err("offline fixture refuses a live-HID token".into());
    }
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() == 2 && args[0] == "--change" {
        let input: Vec<Value> = serde_json::from_slice(&fs::read(&args[1])?)?;
        let output: Vec<_> = input
            .into_iter()
            .map(|v| {
                let catalog = ac_device::afx2daw::automation::Catalog::stock(
                    v["slots"].as_u64().unwrap() as u8,
                )
                .unwrap();
                let (_, frame) = catalog
                    .change_feedback(v["previous"].as_f64().unwrap())
                    .unwrap();
                serde_json::from_slice::<Value>(&frame[5..]).unwrap()
            })
            .collect();
        println!("{}", json!({"hardware_io":false,"results":output}));
        return Ok(());
    }
    if args.len() == 3 && args[0] == "--gallery" {
        let renderer = PathBuf::from(&args[1]);
        let out = PathBuf::from(&args[2]);
        fs::create_dir(&out)?;
        let data: Value = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/afx2daw_editor_stock_1.9.22.json"
        ))?;
        let mut raster = Rasterizer::spawn(&renderer)?;
        let mut files = Vec::new();
        for (tid, name) in [
            (46, "reel"),
            (1, "clearq"),
            (2, "compressor"),
            (3, "amp"),
            (4, "cabinet"),
        ] {
            let e = data["effects"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["type_id"] == tid)
                .unwrap()["starting_effect"]
                .clone();
            let doc = settings::decode_native(
                &json!({"VERSION":"antelopecontrol.afx-chain/1","effects":[e],"daw_slots":[0]}),
                4,
            )?;
            let s = Snapshot {
                key: ac_ipc::afx2daw::ChannelKey {
                    device_epoch: 7,
                    lease_id: 1,
                    master: 4,
                    width: 2,
                },
                generation: 1,
                slots: 4,
                desired: doc.clone(),
                confirmed: doc,
                phase: "ready".into(),
                error: None,
                available: (1..=90).map(|t| (t, 16)).collect::<BTreeMap<_, _>>(),
                editable: true,
                hardware: false,
            };
            let graph = Editor::default().draw(&s)?;
            let frame = raster.render(&graph.display, Duration::from_secs(2))?;
            fs::write(out.join(format!("{name}.bgra")), frame)?;
            fs::write(
                out.join(format!("{name}.json")),
                serde_json::to_vec_pretty(&graph.display)?,
            )?;
            files.push(name);
        }
        println!(
            "{}",
            json!({"hardware_io":false,"native_gui_executed":false,"rendered":files})
        );
        return Ok(());
    }
    if args.len() != 1 {
        return Err(
            "usage: afx2daw_editor_fixture INPUT.json | --gallery RENDERER NEW_DIRECTORY".into(),
        );
    }
    let input: Vec<Value> = serde_json::from_slice(&fs::read(&args[0])?)?;
    let results:Vec<_>=input.into_iter().map(|v|{
        let result=(||->Result<Value,String>{
            let document=settings::decode_native(&json!({"VERSION":"antelopecontrol.afx-chain/1","effects":[v["effect"].clone()],"daw_slots":[0]}),4)?;
            let edit=serde_json::from_value(v["edit"].clone()).map_err(|e|e.to_string())?;
            let next=settings::apply_native_edit(&document.effects[0],&edit)?;
            Ok(json!({"type_id":next.type_id,"config":next.config,"enabled":next.enabled}))
        })();
        match result {Ok(effect)=>json!({"ok":true,"effect":effect}),Err(error)=>json!({"ok":false,"error":error})}
    }).collect();
    println!(
        "{}",
        json!({"hardware_io":false,"native_gui_executed":false,"results":results})
    );
    Ok(())
}
