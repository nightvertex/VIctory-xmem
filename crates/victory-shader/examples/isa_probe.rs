//! Translates shader containers and makes a host pipeline of each, so that the
//! driver's own dumps show the host code the translation becomes (RADV:
//! `RADV_DEBUG=asm,cs,ps,mesh,vs`).
//!
//!   cargo run --release -p victory-shader --features host --example isa_probe -- FILE...
//!
//! As the game sets the translator up: an AMD RDNA host with waves of 32 and
//! 64, and the title's view records read on the card (`set_records`; off with
//! `K_RECORDS=0`). `VICTORY_RECORD_PLACES=1` and the other translator switches
//! apply as they do in the game. A pixel program gets a stand-in vertex
//! program, a mesh or vertex program a stand-in pixel program.

use victory_shader::HwStage;
use victory_shader::emit::host::{Host, stub_ps, stub_vs};

fn main() {
    victory_shader::emit::set_host_max_wave(64);
    victory_shader::emit::set_host_rdna(true);
    if std::env::var_os("VICTORY_RADV_BRIDGES").is_none_or(|v| v != "0") {
        victory_shader::emit::set_host_radv(true);
    }
    if std::env::var_os("VICTORY_BVH_HARDWARE").is_some_and(|v| v == "1") {
        victory_shader::emit::set_host_bvh(true);
    }
    if std::env::var("K_RECORDS").map_or(true, |v| v != "0") {
        let views = 1u32 << 21;
        victory_shader::emit::set_view_heap_limit(views - 1);
        victory_shader::emit::set_records(views - 1 - victory_shader::emit::RECORDS_RESERVED);
        victory_shader::emit::set_record_twins(victory_shader::emit::RECORD_TWINS);
        // As the game does (`descriptor/host.rs`): the record is read in the
        // host's copy of the view heap, or the code shown is not this fork's.
        victory_shader::emit::set_records_copy(true);
        if std::env::var("K_VSHARP").map_or(true, |v| v != "0") {
            victory_shader::emit::set_records_vsharp(true);
            if std::env::var("K_TSHARP").map_or(true, |v| v != "0") {
                victory_shader::emit::set_records_tsharp(true);
            }
        }
    }
    let host = match Host::new(false) {
        Ok(host) => host,
        Err(e) => {
            println!("no host: {e}");
            return;
        }
    };
    for path in std::env::args().skip(1) {
        let Ok(bytes) = std::fs::read(&path) else {
            println!("{path}: not read");
            continue;
        };
        let shader = match victory_shader::emit::translate(&bytes) {
            Ok(s) => s,
            Err(e) => {
                println!("{path}: does not translate: {e}");
                continue;
            }
        };
        let made = match shader.stage {
            HwStage::Cs => host.compute_pipeline(&shader).map(|_| ()),
            HwStage::Ps => stub_vs(&shader).and_then(|vs| host.pipeline(&vs, &shader).map(|_| ())),
            HwStage::Ms => host.mesh_pipeline(&shader, &stub_ps()).map(|_| ()),
            _ => host.pipeline(&shader, &stub_ps()).map(|_| ()),
        };
        println!(
            "{path}: {:?}, {} bytes of DXIL, pipeline {made:?}",
            shader.stage,
            shader.dxil.len()
        );
    }
}
