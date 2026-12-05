// gpuprobe holddec <vp9|h264|hevc> <seconds>: create a D3D11 video decoder on
// the NVIDIA GPU (1920x1080, NV12), decode nothing, hold it, exit. Does an
// idle decoder's existence lift the panel's battery refresh cap? (Windows
// Settings' HDR page lifts it with its preview video paused; the page holds
// Media Foundation's media engine and a VP9 decoder.)
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Foundation::HMODULE;
use windows::core::*;

// gpuprobe holdmf <step> <file> <seconds>: Media Foundation up to <step>, then
// hold. Steps: start (MFStartup), devmgr (+ a DXGI device manager with a
// video-capable NVIDIA device), open-sw / open-hw (+ a source reader on the
// file, software or GPU decoding), read-sw / read-hw (+ decode one frame).
pub fn holdmf(step: &str, file: &str, seconds: f64) {
    use windows::Win32::Media::MediaFoundation::*;
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        let mut keep: Vec<IUnknown> = Vec::new();
        let hw = step.ends_with("-hw") || step == "devmgr";
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 4).unwrap();
        let attrs = attrs.unwrap();
        if hw {
            let f: IDXGIFactory1 = CreateDXGIFactory1().unwrap();
            let mut i = 0;
            let adapter = loop {
                let a = f.EnumAdapters1(i).expect("no NVIDIA adapter");
                if a.GetDesc1().unwrap().VendorId == 0x10de {
                    break a;
                }
                i += 1;
            };
            let mut dev = None;
            D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut dev), None, None).unwrap();
            let dev: ID3D11Device = dev.unwrap();
            let mt: ID3D11Multithread = dev.cast().unwrap();
            let _ = mt.SetMultithreadProtected(true);
            let mut token = 0u32;
            let mut mgr = None;
            MFCreateDXGIDeviceManager(&mut token, &mut mgr).unwrap();
            let mgr = mgr.unwrap();
            mgr.ResetDevice(&dev, token).unwrap();
            attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &mgr).unwrap();
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1).unwrap();
            keep.push(mgr.cast().unwrap());
            keep.push(dev.cast().unwrap());
        }
        if step.starts_with("open") || step.starts_with("read") {
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(file), &attrs).unwrap();
            let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let t = MFCreateMediaType().unwrap();
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).unwrap();
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).unwrap();
            let r = reader.SetCurrentMediaType(video, None, &t);
            println!("decoder to NV12: {r:?}");
            if step.starts_with("read") {
                let (mut idx, mut flags, mut ts) = (0u32, 0u32, 0i64);
                let mut sample = None;
                reader.ReadSample(video, 0, Some(&mut idx), Some(&mut flags), Some(&mut ts), Some(&mut sample)).unwrap();
                println!("read a sample: {} (flags {flags:#x}, t {ts})", sample.is_some());
                if let Some(s) = sample {
                    keep.push(s.cast().unwrap());
                }
            }
            keep.push(reader.cast().unwrap());
        }
        println!("holding MF at '{step}' for {seconds} s");
        std::thread::sleep(std::time::Duration::from_secs_f64(seconds));
        drop(keep);
        let _ = MFShutdown();
        println!("released");
    }
}

pub fn holddec(codec: &str, seconds: f64) {
    unsafe {
        let f: IDXGIFactory1 = CreateDXGIFactory1().unwrap();
        let mut i = 0;
        let adapter = loop {
            let a = f.EnumAdapters1(i).expect("no NVIDIA adapter");
            if a.GetDesc1().unwrap().VendorId == 0x10de {
                break a;
            }
            i += 1;
        };
        let mut dev = None;
        D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_VIDEO_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut dev), None, None).unwrap();
        let vd: ID3D11VideoDevice = dev.unwrap().cast().unwrap();
        // "<codec>[-<size>]-frame", e.g. h264-256-frame: a size x size decoder.
        let frame = codec.ends_with("-frame");
        let codec = codec.trim_end_matches("-frame");
        let (codec, side) = match codec.split_once('-') {
            Some((c, s)) => (c, s.parse::<u32>().ok()),
            None => (codec, None),
        };
        let (w, h) = side.map_or((1920, 1080), |s| (s, s));
        let guid = match codec {
            "h264" => D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
            "hevc" => D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
            _ => D3D11_DECODER_PROFILE_VP9_VLD_PROFILE0,
        };
        let desc = D3D11_VIDEO_DECODER_DESC { Guid: guid, SampleWidth: w, SampleHeight: h, OutputFormat: DXGI_FORMAT_NV12 };
        let n = vd.GetVideoDecoderConfigCount(&desc).unwrap();
        let mut cfg = D3D11_VIDEO_DECODER_CONFIG::default();
        vd.GetVideoDecoderConfig(&desc, 0, &mut cfg).unwrap();
        let dec = vd.CreateVideoDecoder(&desc, &cfg).unwrap();
        // "<codec>-frame": one empty decode pass (BeginFrame/EndFrame on an
        // output surface, no bitstream submitted).
        let mut _keep = None;
        if frame {
            let dev: ID3D11Device = vd.cast().unwrap();
            let td = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: (h + 15) & !15,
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
            dev.CreateTexture2D(&td, None, Some(&mut tex)).unwrap();
            let tex = tex.unwrap();
            let vd_desc = D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC { DecodeProfile: guid, ViewDimension: D3D11_VDOV_DIMENSION_TEXTURE2D, Anonymous: D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VDOV { ArraySlice: 0 } } };
            let mut view = None;
            vd.CreateVideoDecoderOutputView(&tex, &vd_desc, Some(&mut view)).unwrap();
            let view = view.unwrap();
            let vc: ID3D11VideoContext = dev.GetImmediateContext().unwrap().cast().unwrap();
            let b = vc.DecoderBeginFrame(&dec, &view, 0, None);
            let e = vc.DecoderEndFrame(&dec);
            println!("empty decode pass: begin {b:?} end {e:?}");
            _keep = Some((tex, view, vc));
        }
        println!("holding a {codec} decoder ({n} configs) for {seconds} s");
        std::thread::sleep(std::time::Duration::from_secs_f64(seconds));
        drop(dec);
        println!("released");
    }
}
