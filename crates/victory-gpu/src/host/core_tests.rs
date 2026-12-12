//! Production CardPlan ownership and completion tests.
use super::*;

#[test]
fn completion_rejects_removed_device_sentinel() {
    assert!(!fence_completion_proven(u64::MAX, 1, true));
    assert!(!fence_completion_proven(1, 1, false));
    assert!(!fence_completion_proven(0, 1, true));
    assert!(!fence_completion_proven(1, 0, true));
    assert!(fence_completion_proven(1, 1, true));
    assert!(fence_completion_proven(2, 1, true));
}

#[test]
#[ignore = "requires isolated native D3D12; actual CardPlan capture and retirement"]
fn production_card_plan_delayed_generations_exact() {
    card_plan_generations(false, false);
}

#[test]
#[ignore = "requires isolated native D3D12; raw immutable fallback"]
fn production_card_plan_raw_fallback_exact() {
    card_plan_generations(true, false);
}

#[test]
#[ignore = "requires isolated native D3D12; allocation failure fallback"]
fn production_card_plan_allocation_failure_exact() {
    card_plan_generations(false, true);
}

fn card_plan_generations(raw: bool, allocation_failure: bool) {
    use windows::core::Interface;
    use std::time::{Duration, Instant};

    let host = super::host().expect("requires D3D12");
    let n = 64usize << 10;
    let first: Vec<u8> = (0..n).map(|i| (i ^ (i >> 7)) as u8).collect();
    let mut second = first.clone();
    second[4096..8192].fill(0x5a);
    second[32768..32772].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
    let at = first.as_ptr() as usize;
    let shadow = crate::shadow::by_address(at as u64, n as u64).unwrap();
    let back = host.read_back_buffer((2 * n) as u64).unwrap();
    let lists = [host.new_list().unwrap(), host.new_list().unwrap()];
    for (i, list) in lists.iter().enumerate() {
        unsafe { list.list.CopyBufferRegion(&back, (i * n) as u64, &shadow.buffer, 0, n as u64); }
        list.close();
    }
    let native: Vec<ID3D12CommandList> = lists.iter().map(|list| list.list.cast().unwrap()).collect();
    let gate: ID3D12Fence = unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap() };
    let done: ID3D12Fence = unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap() };

    // Hold the real host queue while both generations are captured by
    // card_before. Mutate the CPU-side staging before either can execute.
    unsafe { host.queue.Wait(&gate, 1).unwrap(); }
    shadow.placed_copy(at, &first);
    shadow.resend(0, n);
    let release = allocation_failure.then(|| {
        let gate = gate.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            unsafe { if gate.Signal(1).is_err() { std::process::abort(); } }
        })
    });
    let capture = || {
        if allocation_failure {
            host.card_before_with(|_, _| None)
        } else if raw {
            host.card_before_with(|host, dirty| super::send::take_with(host, dirty, false))
        } else {
            host.card_before()
        }.unwrap_or_else(|| std::process::abort())
    };
    let one = capture();
    let fallback_waited = !allocation_failure || unsafe { gate.GetCompletedValue() } == 1;
    if let Some(release) = release { release.join().unwrap(); }
    unsafe { host.queue.ExecuteCommandLists(&[Some(native[0].clone())]); }
    shadow.placed_copy(at, &second);
    shadow.resend(4096, 8192);
    shadow.resend(32768, 32772);
    let two = capture();
    unsafe {
        host.queue.ExecuteCommandLists(&[Some(native[1].clone())]);
        if host.queue.Signal(&done, 1).is_err() { std::process::abort(); }
    }
    std::thread::sleep(Duration::from_millis(20));
    let pending = allocation_failure || unsafe { done.GetCompletedValue() } == 0;
    let owned = one.sends.is_some() && two.sends.is_some();
    let ownership = if allocation_failure { one.sends.is_none() && two.sends.is_none() } else { owned };
    if !allocation_failure {
        unsafe { if gate.Signal(1).is_err() { std::process::abort(); } }
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let completed = unsafe { done.GetCompletedValue() };
        let device_ok = unsafe { host.device.GetDeviceRemovedReason() }.is_ok();
        if fence_completion_proven(completed, 1, device_ok) { break; }
        if !device_ok || completed == u64::MAX || Instant::now() >= deadline {
            eprintln!("CardPlan completion unproven: completed={completed} device_ok={device_ok}");
            std::process::abort();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    host.card_done(one);
    host.card_done(two);
    unsafe {
        let mut ptr = std::ptr::null_mut();
        back.Map(0, None, Some(&mut ptr)).unwrap();
        assert!(!ptr.is_null());
        let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), 2 * n);
        let exact = bytes[..n] == first[..] && bytes[n..] == second[..];
        back.Unmap(0, None);
        assert!(pending && ownership && fallback_waited && exact, "CardPlan must preserve both exact generations");
    }
    for list in &lists { list.reset(); }
    if raw || allocation_failure {
        println!("SGM_CORE_CARDPLAN_FALLBACK_EXACT generations=2 bytes={} raw={raw} allocation_failure={allocation_failure} owned={owned} waited={fallback_waited}", 2 * n);
    } else {
        println!("SGM_CORE_CARDPLAN_EXACT generations=2 bytes={} sparse_ranges=2 owned=1 delayed=1", 2 * n);
    }
}
