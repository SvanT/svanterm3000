// gpuprobe nvprofile ...: NVIDIA driver settings for one test executable,
// through NVAPI's profile database (DRS), as a normal user (the approach of
// ../smp's nvidia_profile.rs). Everything goes into one profile of its own,
// PROFILE, holding only the executables given, so no other program is
// affected; `remove` deletes it again.
//   gpuprobe nvprofile names <id> ...           the driver's names for setting ids
//   gpuprobe nvprofile set <exe> <id>=<value> ...
//   gpuprobe nvprofile clear <id> ...          back to the global value
//   gpuprobe nvprofile show <id> ...
//   gpuprobe nvprofile global [word ...]       the global profile, read only
//   gpuprobe nvprofile remove
// Ids and values are hex (0x...) or decimal.
use std::ffi::c_void;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{s, w};

const PROFILE: &str = "svanterm3000 bench (gpuprobe)";
const UNICODE_MAX: usize = 2048;
const OK: i32 = 0;
const PROFILE_NOT_FOUND: i32 = -163;
const EXECUTABLE_NOT_FOUND: i32 = -166;

type UnicodeString = [u16; UNICODE_MAX];

#[repr(C)]
struct DrsApplication {
    version: u32,
    is_predefined: u32,
    app_name: UnicodeString,
    user_friendly_name: UnicodeString,
    launcher: UnicodeString,
    file_in_folder: UnicodeString,
    flags: u32,
    command_line: UnicodeString,
}

#[repr(C)]
struct DrsProfile {
    version: u32,
    profile_name: UnicodeString,
    gpu_support: u32,
    is_predefined: u32,
    num_of_apps: u32,
    num_of_settings: u32,
}

#[repr(C)]
struct DrsSetting {
    version: u32,
    setting_name: UnicodeString,
    setting_id: u32,
    setting_type: u32,
    setting_location: u32,
    is_current_predefined: u32,
    is_predefined_valid: u32,
    predefined_value: [u32; 1025],
    current_value: [u32; 1025],
}

const fn version<T>(v: u32) -> u32 {
    size_of::<T>() as u32 | (v << 16)
}

fn zeroed<T>() -> Box<T> {
    unsafe { Box::new_zeroed().assume_init() }
}

fn unicode(text: &str) -> Box<UnicodeString> {
    let mut b = zeroed::<UnicodeString>();
    for (slot, unit) in b.iter_mut().zip(text.encode_utf16().take(UNICODE_MAX - 1)) {
        *slot = unit;
    }
    b
}

fn text(u: &UnicodeString) -> String {
    String::from_utf16_lossy(u).trim_end_matches('\0').to_string()
}

fn number(s: &str) -> u32 {
    match s.strip_prefix("0x") {
        Some(h) => u32::from_str_radix(h, 16).expect("hex number"),
        None => s.parse().expect("number"),
    }
}

type Session = *mut c_void;
type Profile = *mut c_void;

struct Api {
    query: unsafe extern "C" fn(u32) -> *mut c_void,
    session: Session,
}

impl Api {
    fn f<F: Copy>(&self, id: u32, name: &str) -> F {
        let p = unsafe { (self.query)(id) };
        assert!(!p.is_null(), "NVAPI {name} (0x{id:08X}) not available");
        unsafe { std::mem::transmute_copy(&p) }
    }

    fn open() -> Api {
        unsafe {
            let module = LoadLibraryW(w!("nvapi64.dll")).expect("nvapi64.dll (NVIDIA driver)");
            let q = GetProcAddress(module, s!("nvapi_QueryInterface")).expect("nvapi_QueryInterface");
            let query: unsafe extern "C" fn(u32) -> *mut c_void = std::mem::transmute(q);
            let mut api = Api { query, session: std::ptr::null_mut() };
            let init: unsafe extern "C" fn() -> i32 = api.f(0x0150E828, "Initialize");
            check(init(), "Initialize");
            let create: unsafe extern "C" fn(*mut Session) -> i32 = api.f(0x0694D52E, "DRS_CreateSession");
            check(create(&mut api.session), "DRS_CreateSession");
            let load: unsafe extern "C" fn(Session) -> i32 = api.f(0x375DBD6B, "DRS_LoadSettings");
            check(load(api.session), "DRS_LoadSettings");
            api
        }
    }

    fn save(&self) {
        let save: unsafe extern "C" fn(Session) -> i32 = self.f(0xFCBC7E14, "DRS_SaveSettings");
        check(unsafe { save(self.session) }, "DRS_SaveSettings");
    }

    fn profile(&self) -> Option<Profile> {
        let find: unsafe extern "C" fn(Session, *const u16, *mut Profile) -> i32 = self.f(0x7E4A9A0B, "DRS_FindProfileByName");
        let mut p = std::ptr::null_mut();
        let r = unsafe { find(self.session, unicode(PROFILE).as_ptr(), &mut p) };
        if r == PROFILE_NOT_FOUND {
            return None;
        }
        check(r, "DRS_FindProfileByName");
        Some(p)
    }

    fn setting(&self, profile: Profile, id: u32) -> Option<(u32, u32)> {
        let get: unsafe extern "C" fn(Session, Profile, u32, *mut DrsSetting) -> i32 = self.f(0x73BF8338, "DRS_GetSetting");
        let mut s = zeroed::<DrsSetting>();
        s.version = version::<DrsSetting>(1);
        (unsafe { get(self.session, profile, id, &mut *s) } == OK).then(|| (s.current_value[0], s.setting_location))
    }

    fn global(&self) -> Profile {
        let get: unsafe extern "C" fn(Session, *mut Profile) -> i32 = self.f(0x617BFF9F, "DRS_GetCurrentGlobalProfile");
        let mut p = std::ptr::null_mut();
        check(unsafe { get(self.session, &mut p) }, "DRS_GetCurrentGlobalProfile");
        p
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        let destroy: unsafe extern "C" fn(Session) -> i32 = self.f(0xDAD9CFF8, "DRS_DestroySession");
        unsafe { destroy(self.session) };
    }
}

fn check(r: i32, what: &str) {
    assert!(r == OK, "NvAPI_{what} failed ({r})");
}

pub fn run(args: &[String]) {
    let api = Api::open();
    match args.first().map(|s| s.as_str()) {
        Some("names") => {
            let name: unsafe extern "C" fn(u32, *mut u16) -> i32 = api.f(0xD61CBE6E, "DRS_GetSettingNameFromId");
            for id in &args[1..] {
                let mut n = zeroed::<UnicodeString>();
                let r = unsafe { name(number(id), n.as_mut_ptr()) };
                println!("{id}: {}", if r == OK { text(&n) } else { format!("unknown ({r})") });
            }
        }
        Some("show") => {
            let global = api.global();
            let profile = api.profile();
            for id in &args[1..] {
                let id = number(id);
                let g = api.setting(global, id).map_or("not set".into(), |v| format!("0x{:X}", v.0));
                let p = profile.and_then(|p| api.setting(p, id)).map_or("-".into(), |v| format!("0x{:X} (location {})", v.0, v.1));
                println!("0x{id:08X}: global {g}, test profile {p}");
            }
        }
        Some("app") => {
            // gpuprobe nvprofile app <exe name> <id> ...: the driver profile
            // an executable belongs to (read only), and those settings in it.
            let find_app: unsafe extern "C" fn(Session, *const u16, *mut Profile, *mut DrsApplication) -> i32 = api.f(0xEEE566B2, "DRS_FindApplicationByName");
            let get_info: unsafe extern "C" fn(Session, Profile, *mut DrsProfile) -> i32 = api.f(0x61CD6FD6, "DRS_GetProfileInfo");
            let mut profile = std::ptr::null_mut();
            let mut app = zeroed::<DrsApplication>();
            app.version = version::<DrsApplication>(4);
            let r = unsafe { find_app(api.session, unicode(&args[1]).as_ptr(), &mut profile, &mut *app) };
            if r != OK {
                return println!("{}: in no profile ({r}): global settings apply", args[1]);
            }
            let mut info = zeroed::<DrsProfile>();
            info.version = version::<DrsProfile>(1);
            let name = if unsafe { get_info(api.session, profile, &mut *info) } == OK { text(&info.profile_name) } else { "?".into() };
            println!("{}: profile \"{name}\"", args[1]);
            for id in &args[2..] {
                let id = number(id);
                // Location 0: set in this profile; otherwise inherited.
                let v = api.setting(profile, id).map_or("not set".into(), |v| format!("0x{:X}{}", v.0, if v.1 == 0 { " (this profile)" } else { " (inherited)" }));
                println!("  0x{id:08X}: {v}");
            }
        }
        Some("global") => {
            // gpuprobe nvprofile global [word ...]: every setting the global
            // profile holds (read only), with the driver's name; with words,
            // only names containing one of them (case ignored). Then the
            // driver's other known setting ids whose names match.
            let enum_settings: unsafe extern "C" fn(Session, Profile, u32, *mut u32, *mut DrsSetting) -> i32 = api.f(0xAE3039DA, "DRS_EnumSettings");
            let name: unsafe extern "C" fn(u32, *mut u16) -> i32 = api.f(0xD61CBE6E, "DRS_GetSettingNameFromId");
            let words: Vec<String> = args[1..].iter().map(|w| w.to_lowercase()).collect();
            let wanted = |n: &str| words.is_empty() || words.iter().any(|w| n.to_lowercase().contains(w));
            let global = api.global();
            let mut seen = std::collections::HashSet::new();
            let mut i = 0;
            loop {
                let mut s = zeroed::<DrsSetting>();
                s.version = version::<DrsSetting>(1);
                let mut count = 1;
                if unsafe { enum_settings(api.session, global, i, &mut count, &mut *s) } != OK || count == 0 {
                    break;
                }
                i += 1;
                seen.insert(s.setting_id);
                let n = text(&s.setting_name);
                if wanted(&n) {
                    let v = if s.setting_type == 0 { format!("0x{:X}", s.current_value[0]) } else { format!("(type {})", s.setting_type) };
                    let d = if s.is_predefined_valid != 0 && s.setting_type == 0 { format!(", default 0x{:X}", s.predefined_value[0]) } else { String::new() };
                    println!("0x{:08X} {n}: {v}{d}{}", s.setting_id, if s.is_current_predefined != 0 { "" } else { " (changed)" });
                }
            }
            println!("({i} settings in the global profile)");
            let avail: unsafe extern "C" fn(*mut u32, *mut u32) -> i32 = api.f(0xF020614A, "DRS_EnumAvailableSettingIds");
            let mut ids = vec![0u32; 8192];
            let mut n = ids.len() as u32;
            if unsafe { avail(ids.as_mut_ptr(), &mut n) } == OK && !words.is_empty() {
                for &id in &ids[..n as usize] {
                    let mut t = zeroed::<UnicodeString>();
                    if !seen.contains(&id) && unsafe { name(id, t.as_mut_ptr()) } == OK && wanted(&text(&t)) {
                        println!("0x{id:08X} {} (known, not in the global profile)", text(&t));
                    }
                }
            }
        }
        Some("set") => {
            let exe = std::fs::canonicalize(&args[1]).expect("exe path").to_string_lossy().trim_start_matches(r"\\?\").to_string();
            let profile = api.profile().unwrap_or_else(|| {
                let create: unsafe extern "C" fn(Session, *mut DrsProfile, *mut Profile) -> i32 = api.f(0xCC176068, "DRS_CreateProfile");
                let mut info = zeroed::<DrsProfile>();
                info.version = version::<DrsProfile>(1);
                info.profile_name = *unicode(PROFILE);
                let mut p = std::ptr::null_mut();
                check(unsafe { create(api.session, &mut *info, &mut p) }, "DRS_CreateProfile");
                p
            });
            // The executable, by full path, unless already in this profile.
            let find_app: unsafe extern "C" fn(Session, *const u16, *mut Profile, *mut DrsApplication) -> i32 = api.f(0xEEE566B2, "DRS_FindApplicationByName");
            let mut owner = std::ptr::null_mut();
            let mut app = zeroed::<DrsApplication>();
            app.version = version::<DrsApplication>(4);
            let r = unsafe { find_app(api.session, unicode(&exe).as_ptr(), &mut owner, &mut *app) };
            let here = r == OK && owner == profile && text(&app.app_name).replace('/', "\\").eq_ignore_ascii_case(&exe);
            if !here {
                if r != OK && r != EXECUTABLE_NOT_FOUND {
                    check(r, "DRS_FindApplicationByName");
                }
                let create_app: unsafe extern "C" fn(Session, Profile, *mut DrsApplication) -> i32 = api.f(0x4347A9DE, "DRS_CreateApplication");
                let mut entry = zeroed::<DrsApplication>();
                entry.version = version::<DrsApplication>(4);
                entry.app_name = *unicode(&exe);
                check(unsafe { create_app(api.session, profile, &mut *entry) }, "DRS_CreateApplication");
                println!("added {exe} to profile \"{PROFILE}\"");
            }
            let set: unsafe extern "C" fn(Session, Profile, *mut DrsSetting) -> i32 = api.f(0x577DD202, "DRS_SetSetting");
            for pair in &args[2..] {
                let (id, value) = pair.split_once('=').expect("<id>=<value>");
                let mut s = zeroed::<DrsSetting>();
                s.version = version::<DrsSetting>(1);
                s.setting_id = number(id);
                s.current_value[0] = number(value);
                check(unsafe { set(api.session, profile, &mut *s) }, &format!("DRS_SetSetting {id}"));
                println!("set {id} = {value}");
            }
            api.save();
        }
        Some("clear") => {
            let Some(profile) = api.profile() else { return println!("no test profile") };
            let delete: unsafe extern "C" fn(Session, Profile, u32) -> i32 = api.f(0xE4A26362, "DRS_DeleteProfileSetting");
            for id in &args[1..] {
                let r = unsafe { delete(api.session, profile, number(id)) };
                println!("cleared {id} ({r})");
            }
            api.save();
        }
        Some("remove") => {
            let Some(profile) = api.profile() else { return println!("no test profile") };
            let delete: unsafe extern "C" fn(Session, Profile) -> i32 = api.f(0x17093206, "DRS_DeleteProfile");
            check(unsafe { delete(api.session, profile) }, "DRS_DeleteProfile");
            api.save();
            println!("removed profile \"{PROFILE}\"");
        }
        _ => println!("usage: gpuprobe nvprofile names|show|set|clear|remove ..."),
    }
}
