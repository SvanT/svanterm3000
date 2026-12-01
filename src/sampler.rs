// A sampling profiler for one thread, in bench builds only: with
// SVPROFILE=<file>, a thread pauses the registered thread every ~1 ms,
// walks its stack (x64 unwind data, no frame pointers needed) and resumes
// it. At exit the addresses are resolved with the exe's .pdb and the file
// gets each function's share of samples: self (at the top of the stack) and
// total (anywhere on it). Windows' own samplers (ETW: samply, wpr) need
// admin rights; this doesn't.
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::Debug::*;
use windows::Win32::System::Threading::*;

const DEPTH: usize = 64;

struct Profile {
    target: Option<isize>,
    // Each sample's stack, innermost first; zeros pad.
    stacks: Vec<[u64; DEPTH]>,
}

static P: Mutex<Profile> = Mutex::new(Profile { target: None, stacks: Vec::new() });

/// Profile the calling thread, named `name` (if SVPROFILE is set, and
/// SVPROFILETHREAD names it: "ssh" when unset, or "ui").
pub fn register_current_thread(name: &str) {
    if std::env::var_os("SVPROFILE").is_none() || std::env::var("SVPROFILETHREAD").as_deref().unwrap_or("ssh") != name {
        return;
    }
    let Ok(h) = (unsafe { OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, false, GetCurrentThreadId()) }) else { return };
    let target = h.0 as isize;
    // The thread's stack, so a walk never reads outside it.
    let (mut low, mut high) = (0usize, 0usize);
    unsafe { GetCurrentThreadStackLimits(&mut low, &mut high) };
    P.lock().unwrap().target = Some(target);
    std::thread::Builder::new()
        .name("sampler".into())
        .spawn(move || run(target, low as u64, high as u64))
        .ok();
}

static STOP: AtomicBool = AtomicBool::new(false);

fn run(target: isize, low: u64, high: u64) {
    let h = HANDLE(target as *mut _);
    // Unwinding reads tables guarded by the loader's locks: if the paused
    // thread held one (loading a DLL) the walk would wait forever, so start
    // after startup's DLL loads.
    std::thread::sleep(Duration::from_secs(2));
    // Room for ~10 minutes at 1 kHz without allocating while the target is
    // paused (it could hold the heap lock).
    let mut buf: Vec<[u64; DEPTH]> = Vec::with_capacity(600_000);
    loop {
        std::thread::sleep(Duration::from_millis(1));
        if buf.len() == buf.capacity() || STOP.load(Ordering::Acquire) {
            break;
        }
        let mut stack = [0u64; DEPTH];
        unsafe {
            if SuspendThread(h) == u32::MAX {
                break;
            }
            // Also waits until the thread has actually stopped.
            let mut ctx = CONTEXT { ContextFlags: CONTEXT_FULL_AMD64, ..Default::default() };
            if GetThreadContext(h, &mut ctx).is_ok() {
                walk(&mut ctx, &mut stack, low, high);
            }
            ResumeThread(h);
        }
        if stack[0] != 0 {
            buf.push(stack);
            if buf.len() % 1000 == 0 {
                P.lock().unwrap().stacks = buf.clone();
            }
        }
    }
    P.lock().unwrap().stacks = buf;
}

// Unwind with the x64 unwind tables, as debuggers do.
// Stops at the stack's end or anything that doesn't look like a frame.
unsafe fn walk(ctx: &mut CONTEXT, out: &mut [u64; DEPTH], low: u64, high: u64) {
    for (i, slot) in out.iter_mut().enumerate() {
        let (pc, sp) = (ctx.Rip, ctx.Rsp);
        if pc == 0 || sp < low || sp + 8 > high {
            break;
        }
        *slot = pc;
        let mut base = 0u64;
        let entry = unsafe { RtlLookupFunctionEntry(pc, &mut base, None) };
        if entry.is_null() {
            // Only the innermost function can be a leaf (no unwind data):
            // its return address is on top of the stack.
            if i > 0 {
                break;
            }
            ctx.Rip = unsafe { *(sp as *const u64) };
            ctx.Rsp = sp + 8;
        } else {
            let mut data = std::ptr::null_mut();
            let mut frame = 0u64;
            unsafe { RtlVirtualUnwind(RTL_VIRTUAL_UNWIND_HANDLER_TYPE(0), base, pc, entry, ctx, &mut data, &mut frame, None) };
            if ctx.Rsp <= sp {
                break;
            }
        }
    }
}

/// Write the profile to SVPROFILE.
pub fn dump() {
    let Ok(path) = std::env::var("SVPROFILE") else { return };
    STOP.store(true, Ordering::Release);
    std::thread::sleep(Duration::from_millis(30));
    let (stacks, target) = {
        let p = P.lock().unwrap();
        (p.stacks.clone(), p.target)
    };
    if let Some(t) = target {
        unsafe {
            let _ = CloseHandle(HANDLE(t as *mut _));
        }
    }
    let process = unsafe { windows::Win32::System::Threading::GetCurrentProcess() };
    unsafe {
        SymSetOptions(SYMOPT_UNDNAME | SYMOPT_DEFERRED_LOADS);
        let _ = SymInitializeW(process, None, true);
    }
    let mut names: HashMap<u64, String> = HashMap::new();
    let mut name = |addr: u64| -> String {
        names
            .entry(addr)
            .or_insert_with(|| unsafe {
                #[repr(C)]
                struct Buf {
                    info: SYMBOL_INFOW,
                    name: [u16; 512],
                }
                let mut b: Buf = std::mem::zeroed();
                b.info.SizeOfStruct = std::mem::size_of::<SYMBOL_INFOW>() as u32;
                b.info.MaxNameLen = 512;
                // Return addresses point after the call: look up the call itself.
                if SymFromAddrW(process, addr - 1, None, &mut b.info).is_ok() {
                    let p = b.info.Name.as_ptr();
                    let len = b.info.NameLen as usize;
                    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
                } else {
                    format!("{addr:#x}")
                }
            })
            .clone()
    };
    let mut own: HashMap<String, u32> = HashMap::new();
    let mut total: HashMap<String, u32> = HashMap::new();
    for s in &stacks {
        let mut seen = std::collections::HashSet::new();
        for (i, &pc) in s.iter().take_while(|&&pc| pc != 0).enumerate() {
            let n = name(if i == 0 { pc + 1 } else { pc });
            if i == 0 {
                *own.entry(n.clone()).or_default() += 1;
            }
            if seen.insert(n.clone()) {
                *total.entry(n).or_default() += 1;
            }
        }
    }
    let count = stacks.len().max(1) as f64;
    let table = |m: &HashMap<String, u32>, top: usize| {
        let mut v: Vec<_> = m.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1));
        v.iter().take(top).map(|(n, c)| format!("{:6.2}%  {}\n", **c as f64 / count * 100.0, n)).collect::<String>()
    };
    let out = format!("{} samples\n\n== self\n{}\n== total\n{}", stacks.len(), table(&own, 60), table(&total, 120));
    let _ = std::fs::write(path, out);
}
