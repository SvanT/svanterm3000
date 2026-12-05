// Keeps the laptop panel at its full refresh on battery.
//
// On battery the NVIDIA driver holds each frame of ordinary (non-G-SYNC)
// windows for 9.72 ms (~103 Hz) on the 240 Hz panel, while Windows still
// reports 240 Hz: a "virtual refresh" set at boot. It lifts the cap while a
// hardware video decoder that has run a decode pass exists, and puts it back
// the moment that decoder is released (bisected 2026-12-05,
// docs/240hz-vrr-notes.md: no measurable power cost). So the app keeps one: a
// small H.264 decoder on the NVIDIA GPU, one empty decode pass (no bitstream),
// then held for the app's life, through charger plugs and unplugs. A thread
// remakes it if the device is lost (driver reset). SVVIDEOHOLD=0: none.
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::*;

const SIDE: u32 = 256;

pub fn start() {
    if std::env::var_os("SVVIDEOHOLD").is_some_and(|v| v == "0") {
        return;
    }
    let _ = std::thread::Builder::new().name("videohold".into()).spawn(|| {
        // After the first window's device and frame: not competing with them
        // for the driver at startup.
        std::thread::sleep(std::time::Duration::from_secs(2));
        loop {
            // None: no NVIDIA GPU or no decoder there; nothing to hold.
            let Some(held) = hold() else { return };
            while unsafe { held.0.GetDeviceRemovedReason() }.is_ok() {
                std::thread::sleep(std::time::Duration::from_secs(5));
            }
            drop(held);
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    });
}

type Held = (ID3D11Device, ID3D11VideoDecoder, ID3D11Texture2D, ID3D11VideoDecoderOutputView);

fn hold() -> Option<Held> {
    unsafe {
        let f: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let adapter = (0..).map_while(|i| f.EnumAdapters1(i).ok()).find(|a| a.GetDesc1().is_ok_and(|d| d.VendorId == 0x10de))?;
        let mut dev = None;
        D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_VIDEO_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut dev), None, None).ok()?;
        let dev = dev?;
        let vd: ID3D11VideoDevice = dev.cast().ok()?;
        let profile = D3D11_DECODER_PROFILE_H264_VLD_NOFGT;
        let desc = D3D11_VIDEO_DECODER_DESC { Guid: profile, SampleWidth: SIDE, SampleHeight: SIDE, OutputFormat: DXGI_FORMAT_NV12 };
        let mut cfg = D3D11_VIDEO_DECODER_CONFIG::default();
        vd.GetVideoDecoderConfig(&desc, 0, &mut cfg).ok()?;
        let dec = vd.CreateVideoDecoder(&desc, &cfg).ok()?;
        let td = D3D11_TEXTURE2D_DESC {
            Width: SIDE,
            Height: SIDE,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_DECODER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        dev.CreateTexture2D(&td, None, Some(&mut tex)).ok()?;
        let tex = tex?;
        let vdesc = D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC { DecodeProfile: profile, ViewDimension: D3D11_VDOV_DIMENSION_TEXTURE2D, Anonymous: D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VDOV { ArraySlice: 0 } } };
        let mut view = None;
        vd.CreateVideoDecoderOutputView(&tex, &vdesc, Some(&mut view)).ok()?;
        let view = view?;
        let vc: ID3D11VideoContext = dev.GetImmediateContext().ok()?.cast().ok()?;
        vc.DecoderBeginFrame(&dec, &view, 0, None).ok()?;
        vc.DecoderEndFrame(&dec).ok()?;
        Some((dev, dec, tex, view))
    }
}
