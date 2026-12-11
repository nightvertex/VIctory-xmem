//! Two presented planes as one image: the console's display puts the second
//! (the interface) over the first (the scene), each scaled to the screen.
//! Grand Theft Auto VI presents so on Series S.
//!
//! From the codec-d/cool_fox fork (641835a4, 581b0cb9).

use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{PCSTR, s};

use crate::host::Host;

const SOURCE: &str = r#"
#define RS "DescriptorTable(SRV(t0, numDescriptors=2), visibility=SHADER_VISIBILITY_PIXEL), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_LINEAR, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP)"
Texture2D<float4> scene : register(t0);
Texture2D<float4> over : register(t1);
SamplerState smooth_ : register(s0);
struct V { float4 at : SV_Position; float2 uv : TEXCOORD0; };
[RootSignature(RS)]
V vs(uint id : SV_VertexID) {
    V v;
    v.uv = float2((id << 1) & 2, id & 2);
    v.at = float4(v.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    return v;
}

float3 srgb_to_linear(float3 c) {
    c = saturate(c);
    float3 lo = c / 12.92;
    float3 hi = pow(max((c + 0.055) / 1.055, 0.0), 2.4);
    return (c <= 0.04045) ? lo : hi;
}

float3 bt709_to_bt2020(float3 c) {
    return float3(
        0.6274040 * c.r + 0.3292820 * c.g + 0.0433136 * c.b,
        0.0690970 * c.r + 0.9195400 * c.g + 0.0113612 * c.b,
        0.0163916 * c.r + 0.0880132 * c.g + 0.8955950 * c.b
    );
}

float3 pq_to_nits(float3 pq) {
    float3 p = pow(max(pq, 0.0), 1.0 / 78.84375);
    float3 num = max(p - 0.8359375, 0.0);
    float3 den = max(18.8515625 - 18.6875 * p, 1e-6);
    return pow(num / den, 1.0 / 0.1593017578125) * 10000.0;
}

float3 nits_to_pq(float3 nits) {
    float3 y = pow(saturate(nits / 10000.0), 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * y) / (1.0 + 18.6875 * y), 78.84375);
}

// ITU-R BT.2408 reference diffuse white for SDR UI composited onto HDR10.
static const float SDR_UI_NITS = 203.0;

float3 premul_srgb_ui_to_linear709(float4 o) {
    float a = saturate(o.a);
    float3 cov = (a > 1e-4) ? saturate(min(o.rgb, a) / a) : float3(0.0, 0.0, 0.0);
    float3 add_ = max(o.rgb - a, 0.0);
    return srgb_to_linear(cov) * a + srgb_to_linear(add_);
}

[RootSignature(RS)]
float4 ps(V v) : SV_Target {
    float4 s = scene.SampleLevel(smooth_, v.uv, 0);
    float4 o = over.SampleLevel(smooth_, v.uv, 0);
    return float4(max(o.rgb + s.rgb * (1 - saturate(o.a)), 0), 1);
}

// SDR premultiplied UI plane (sRGB / BT.709) composited over an HDR10 PQ BT.2020 scene.
[RootSignature(RS)]
float4 ps_hdr10_sdr_ui(V v) : SV_Target {
    float4 s = scene.SampleLevel(smooth_, v.uv, 0);
    float4 o = over.SampleLevel(smooth_, v.uv, 0);
    float a = saturate(o.a);
    if (a <= 1e-4 && max(o.r, max(o.g, o.b)) <= 1e-4) {
        return float4(s.rgb, 1.0);
    }
    float3 scene_nits = pq_to_nits(s.rgb);
    float3 ui_nits = bt709_to_bt2020(premul_srgb_ui_to_linear709(o)) * SDR_UI_NITS;
    float3 out_nits = max(ui_nits + scene_nits * (1.0 - a), 0.0);
    return float4(nits_to_pq(out_nits), 1.0);
}

// HDR10 PQ UI plane (already PQ BT.2020) composited over an HDR10 PQ BT.2020 scene.
[RootSignature(RS)]
float4 ps_hdr10_hdr_ui(V v) : SV_Target {
    float4 s = scene.SampleLevel(smooth_, v.uv, 0);
    float4 o = over.SampleLevel(smooth_, v.uv, 0);
    float a = saturate(o.a);
    if (a <= 1e-4 && max(o.r, max(o.g, o.b)) <= 1e-4) {
        return float4(s.rgb, 1.0);
    }
    float3 scene_nits = pq_to_nits(s.rgb);
    float3 ui_nits = pq_to_nits(o.rgb);
    float3 out_nits = max(ui_nits + scene_nits * (1.0 - a), 0.0);
    return float4(nits_to_pq(out_nits), 1.0);
}

// SDR premultiplied UI plane (sRGB / BT.709) composited over a linear scRGB scene (1.0 = 80 nits).
[RootSignature(RS)]
float4 ps_scrgb_sdr_ui(V v) : SV_Target {
    float4 s = scene.SampleLevel(smooth_, v.uv, 0);
    float4 o = over.SampleLevel(smooth_, v.uv, 0);
    float a = saturate(o.a);
    if (a <= 1e-4 && max(o.r, max(o.g, o.b)) <= 1e-4) {
        return float4(s.rgb, 1.0);
    }
    float3 ui_scrgb = premul_srgb_ui_to_linear709(o) * (SDR_UI_NITS / 80.0);
    return float4(max(ui_scrgb + s.rgb * (1.0 - a), 0.0), 1.0);
}

// The interface plane alone, scaled, its premultiplied alpha kept: for frame
// generation, which composes it over every frame itself.
[RootSignature(RS)]
float4 plane(V v) : SV_Target {
    return over.SampleLevel(smooth_, v.uv, 0);
}

// Resamples an SDR sRGB UI plane into an HDR10 PQ BT.2020 target, preserving alpha.
[RootSignature(RS)]
float4 plane_sdr_to_pq(V v) : SV_Target {
    float4 o = over.SampleLevel(smooth_, v.uv, 0);
    float a = saturate(o.a);
    if (a <= 1e-4 && max(o.r, max(o.g, o.b)) <= 1e-4) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }
    float3 ui_nits = bt709_to_bt2020(premul_srgb_ui_to_linear709(o)) * SDR_UI_NITS;
    return float4(nits_to_pq(ui_nits), a);
}
"#;

/// Color-space transfer used when compositing the overlay plane over the scene.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlendMode {
    /// SDR over SDR (or same-space linear).
    Sdr,
    /// Premultiplied sRGB BT.709 UI over an HDR10 ST.2084 PQ BT.2020 scene.
    Hdr10SdrUi,
    /// HDR10 ST.2084 PQ BT.2020 overlay over an HDR10 ST.2084 PQ BT.2020 scene.
    Hdr10HdrUi,
    /// Premultiplied sRGB BT.709 UI over a linear scRGB (`RGBA16F`) scene.
    ScRgbSdrUi,
}

pub(crate) struct Composer {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    pso_hdr10_sdr_ui: Option<ID3D12PipelineState>,
    pso_hdr10_hdr_ui: Option<ID3D12PipelineState>,
    pso_scrgb_sdr_ui: Option<ID3D12PipelineState>,
    plane: ID3D12PipelineState,
    plane_sdr_to_pq: Option<ID3D12PipelineState>,
    views: Vec<ID3D12DescriptorHeap>,
    step: u32,
}
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Composer {}
// SAFETY: as above.
unsafe impl Sync for Composer {}

fn compile(entry: PCSTR, target: PCSTR) -> windows::core::Result<ID3DBlob> {
    let mut code: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; the out pointer is
    // ours.
    unsafe {
        D3DCompile(
            SOURCE.as_ptr().cast(),
            SOURCE.len(),
            s!("compose"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            None,
        )?;
    }
    code.ok_or_else(windows::core::Error::empty)
}

impl Composer {
    pub(crate) fn new(host: &Host, format: DXGI_FORMAT) -> windows::core::Result<Self> {
        let (vs, ps, plane) = (
            compile(s!("vs"), s!("vs_5_1"))?,
            compile(s!("ps"), s!("ps_5_1"))?,
            compile(s!("plane"), s!("ps_5_1"))?,
        );
        let hdr10_target = format == DXGI_FORMAT_R10G10B10A2_UNORM;
        let scrgb_target = format == DXGI_FORMAT_R16G16B16A16_FLOAT;
        let ps_hdr10_sdr_ui = hdr10_target
            .then(|| compile(s!("ps_hdr10_sdr_ui"), s!("ps_5_1")))
            .transpose()?;
        let ps_hdr10_hdr_ui = hdr10_target
            .then(|| compile(s!("ps_hdr10_hdr_ui"), s!("ps_5_1")))
            .transpose()?;
        let plane_sdr_to_pq = hdr10_target
            .then(|| compile(s!("plane_sdr_to_pq"), s!("ps_5_1")))
            .transpose()?;
        let ps_scrgb_sdr_ui = scrgb_target
            .then(|| compile(s!("ps_scrgb_sdr_ui"), s!("ps_5_1")))
            .transpose()?;
        // SAFETY: the blobs' own bytes, alive through the calls.
        unsafe {
            let bytes = |b: &ID3DBlob| {
                std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())
            };
            let device = &host.device;
            let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes(&vs))?;
            let code = |b: &ID3DBlob| D3D12_SHADER_BYTECODE {
                pShaderBytecode: b.GetBufferPointer(),
                BytecodeLength: b.GetBufferSize(),
            };
            let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: code(&vs),
                PS: code(&ps),
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            desc.RTVFormats[0] = format;
            desc.BlendState.RenderTarget[0].RenderTargetWriteMask =
                D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
            let pso = device.CreateGraphicsPipelineState(&desc)?;
            desc.PS = code(&plane);
            let plane = device.CreateGraphicsPipelineState(&desc)?;
            let mut make_opt = |blob: Option<ID3DBlob>| -> windows::core::Result<Option<ID3D12PipelineState>> {
                let Some(b) = blob else {
                    return Ok(None);
                };
                desc.PS = code(&b);
                Ok(Some(device.CreateGraphicsPipelineState(&desc)?))
            };
            let pso_hdr10_sdr_ui = make_opt(ps_hdr10_sdr_ui)?;
            let pso_hdr10_hdr_ui = make_opt(ps_hdr10_hdr_ui)?;
            let pso_scrgb_sdr_ui = make_opt(ps_scrgb_sdr_ui)?;
            let plane_sdr_to_pq = make_opt(plane_sdr_to_pq)?;
            Ok(Composer {
                root,
                pso,
                pso_hdr10_sdr_ui,
                pso_hdr10_hdr_ui,
                pso_scrgb_sdr_ui,
                plane,
                plane_sdr_to_pq,
                views: Vec::new(),
                step: device
                    .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV),
            })
        }
    }

    /// Each presenter command-list slot owns its own pair of SRVs. The swap
    /// chain may have several outstanding presents; the slot is selected by
    /// the completion fence, and its descriptors are only overwritten on reuse.
    ///
    /// The planes go into `rect` (left, top, width, height) of `back`, a
    /// render target of `back_size`; outside it is black (the bars of
    /// [`crate::pillarbox`]).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &mut self,
        host: &Host,
        slot: usize,
        list: &ID3D12GraphicsCommandList,
        planes: [(&ID3D12Resource, DXGI_FORMAT); 2],
        back: &ID3D12Resource,
        back_size: (u32, u32),
        rect: (u32, u32, u32, u32),
        mode: BlendMode,
    ) -> windows::core::Result<()> {
        let pso = match mode {
            BlendMode::Hdr10SdrUi => self.pso_hdr10_sdr_ui.as_ref().unwrap_or(&self.pso),
            BlendMode::Hdr10HdrUi => self.pso_hdr10_hdr_ui.as_ref().unwrap_or(&self.pso),
            BlendMode::ScRgbSdrUi => self.pso_scrgb_sdr_ui.as_ref().unwrap_or(&self.pso),
            BlendMode::Sdr => &self.pso,
        }
        .clone();
        let black = [0.0, 0.0, 0.0, 1.0];
        self.draw(host, slot, list, &pso, planes, (back, back_size), rect, black)
    }

    /// `plane` (pixel-shader readable) scaled into `rect` of `target` (a
    /// render target of `size`), alpha and all, transparent around it. Uses
    /// `slot`'s views like [`record`](Self::record). When `sdr_to_pq` is true,
    /// encodes the SDR sRGB UI plane into HDR10 ST.2084 PQ BT.2020.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn resample(
        &mut self,
        host: &Host,
        slot: usize,
        list: &ID3D12GraphicsCommandList,
        plane: (&ID3D12Resource, DXGI_FORMAT),
        target: &ID3D12Resource,
        size: (u32, u32),
        rect: (u32, u32, u32, u32),
        sdr_to_pq: bool,
    ) -> windows::core::Result<()> {
        let pso = if sdr_to_pq {
            self.plane_sdr_to_pq.as_ref().unwrap_or(&self.plane)
        } else {
            &self.plane
        }
        .clone();
        let clear = [0.0; 4];
        self.draw(host, slot, list, &pso, [plane, plane], (target, size), rect, clear)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        host: &Host,
        slot: usize,
        list: &ID3D12GraphicsCommandList,
        pso: &ID3D12PipelineState,
        planes: [(&ID3D12Resource, DXGI_FORMAT); 2],
        (back, (back_width, back_height)): (&ID3D12Resource, (u32, u32)),
        (left, top, width, height): (u32, u32, u32, u32),
        around: [f32; 4],
    ) -> windows::core::Result<()> {
        while self.views.len() <= slot {
            let heap = unsafe {
                host.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: 2,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })?
            };
            self.views.push(heap);
        }
        let views = &self.views[slot];
        // SAFETY: an open list; the views are made in slots no frame in flight
        // reads; live textures.
        unsafe {
            let (cpu, gpu) = (
                views.GetCPUDescriptorHandleForHeapStart(),
                views.GetGPUDescriptorHandleForHeapStart(),
            );
            for (i, plane) in planes.iter().enumerate() {
                let at = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: cpu.ptr + (i * self.step as usize),
                };
                let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: plane.1,
                    ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D12_TEX2D_SRV {
                            MipLevels: 1,
                            ..Default::default()
                        },
                    },
                };
                host.device
                    .CreateShaderResourceView(Some(plane.0), Some(&desc), at);
            }
            let rtv = host.rtv(Some(back), None);
            if (left, top, width, height) != (0, 0, back_width, back_height) {
                list.ClearRenderTargetView(rtv, &around, None);
            }
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.SetDescriptorHeaps(&[Some(views.clone())]);
            list.SetGraphicsRootSignature(&self.root);
            list.SetPipelineState(pso);
            list.SetGraphicsRootDescriptorTable(0, gpu);
            list.IASetPrimitiveTopology(
                windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            );
            list.RSSetViewports(&[D3D12_VIEWPORT {
                TopLeftX: left as f32,
                TopLeftY: top as f32,
                Width: width as f32,
                Height: height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]);
            list.RSSetScissorRects(&[windows::Win32::Foundation::RECT {
                left: left as i32,
                top: top as i32,
                right: (left + width) as i32,
                bottom: (top + height) as i32,
            }]);
            list.DrawInstanced(3, 1, 0, 0);
        }
        Ok(())
    }
}

/// Select a legal float-sampled view of a display plane, preserving a typed
/// resource's format. Typeless resources use the corresponding display type.
pub(crate) fn view(d: &D3D12_RESOURCE_DESC) -> Option<DXGI_FORMAT> {
    if d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || d.DepthOrArraySize != 1
        || d.SampleDesc.Count != 1
        || d.Flags.contains(D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE)
    {
        return None;
    }
    match d.Format.0 {
        9 => Some(DXGI_FORMAT_R16G16B16A16_FLOAT),
        23 => Some(DXGI_FORMAT_R10G10B10A2_UNORM),
        27 => Some(DXGI_FORMAT_R8G8B8A8_UNORM),
        90 => Some(DXGI_FORMAT_B8G8R8A8_UNORM),
        10 | 11 | 13 | 24 | 26 | 28 | 29 | 31 | 67 | 87 | 91 => Some(d.Format),
        _ => None,
    }
}

#[cfg(all(test, feature = "diagnostics"))]
mod tests {
    use super::*;

    #[test]
    fn composes_scaled_premultiplied_plane_on_gpu() {
        let Some(host) = crate::host::host() else {
            eprintln!("skipping display-plane readback: no D3D12 device");
            return;
        };
        let format = DXGI_FORMAT_R8G8B8A8_UNORM;
        let mut compositor = Composer::new(host, format).unwrap();
        let list = host.new_list().unwrap();
        let texture = |width: u64| -> ID3D12Resource {
            let mut resource = None;
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: width,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES {
                            Type: D3D12_HEAP_TYPE_DEFAULT,
                            ..Default::default()
                        },
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        None,
                        &mut resource,
                    )
                    .unwrap()
            };
            resource.unwrap()
        };
        // A half-red base at one resolution. The overlay at output resolution
        // contains transparent, half-opaque green and fully opaque blue pixels.
        let base = texture(1);
        let overlay = texture(3);
        let output = texture(3);
        let target = D3D12_RESOURCE_STATE_RENDER_TARGET;
        let read = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
        let cmds = &list.list;
        unsafe {
            cmds.ClearRenderTargetView(host.rtv(Some(&base), None), &[0.5, 0.0, 0.0, 1.0], None);
            let overlay_rtv = host.rtv(Some(&overlay), None);
            let colors = [
                [0.0, 0.0, 0.0, 0.0],
                [0.0, 0.5, 0.0, 0.5],
                [0.0, 0.0, 1.0, 1.0],
            ];
            for (i, color) in colors.iter().enumerate() {
                let rect = windows::Win32::Foundation::RECT {
                    left: i as i32,
                    right: i as i32 + 1,
                    top: 0,
                    bottom: 1,
                };
                cmds.ClearRenderTargetView(overlay_rtv, color, Some(&[rect]));
            }
            cmds.ResourceBarrier(&[
                crate::host::transition(&base, target, read),
                crate::host::transition(&overlay, target, read),
            ]);
            compositor
                .record(
                    host,
                    0,
                    cmds,
                    [(&base, format), (&overlay, format)],
                    &output,
                    (3, 1),
                    (0, 0, 3, 1),
                    BlendMode::Sdr,
                )
                .unwrap();
            cmds.ResourceBarrier(&[crate::host::transition(
                &output,
                target,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            let (buffer, footprint) =
                crate::capture::read_back(&host.device, cmds, &output).unwrap();
            list.close();
            host.execute(&[&list]);
            host.device.GetDeviceRemovedReason().unwrap();
            let mut mapped = std::ptr::null_mut();
            buffer.Map(0, None, Some(&mut mapped)).unwrap();
            let start = mapped.cast::<u8>().add(footprint.Offset as usize);
            let pixels: [u8; 12] = std::slice::from_raw_parts(start, 12).try_into().unwrap();
            buffer.Unmap(0, None);
            for (actual, expected) in pixels
                .iter()
                .zip([128, 0, 0, 255, 64, 128, 0, 255, 0, 0, 255, 255])
            {
                assert!(
                    actual.abs_diff(expected) <= 1,
                    "unexpected composite {pixels:?}"
                );
            }
            eprintln!("D3D12 display-plane readback RGBA: {pixels:?}");
        }
    }
}

#[cfg(test)]
mod hdr_tests {
    use super::*;

    /// Composites an 8-bit SDR sRGB UI plane over a 10-bit HDR10 PQ BT.2020
    /// scene on the GPU and verifies:
    /// 1. Transparent UI pixel passes the HDR10 PQ scene through unchanged.
    /// 2. Opaque SDR white UI pixel maps to ITU-R BT.2408 reference white
    ///    (~203 nits -> PQ ~0.5807 -> 10-bit ~594, NOT 1023 / 10,000 nits).
    /// 3. Half-opaque SDR white UI blends in linear nits over the HDR10 scene.
    #[test]
    fn composes_sdr_ui_over_hdr10_scene_on_gpu() {
        let Some(host) = crate::host::host() else {
            eprintln!("skipping HDR10 display-plane readback: no D3D12 device");
            return;
        };
        let hdr_fmt = DXGI_FORMAT_R10G10B10A2_UNORM;
        let sdr_fmt = DXGI_FORMAT_R8G8B8A8_UNORM;
        let mut compositor = Composer::new(host, hdr_fmt).unwrap();
        let list = host.new_list().unwrap();
        let make_tex = |width: u64, format: DXGI_FORMAT| -> ID3D12Resource {
            let mut resource = None;
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: width,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES {
                            Type: D3D12_HEAP_TYPE_DEFAULT,
                            ..Default::default()
                        },
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        None,
                        &mut resource,
                    )
                    .unwrap()
            };
            resource.unwrap()
        };
        let scene = make_tex(1, hdr_fmt);
        let ui = make_tex(3, sdr_fmt);
        let output = make_tex(3, hdr_fmt);
        let target = D3D12_RESOURCE_STATE_RENDER_TARGET;
        let read = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
        let cmds = &list.list;
        // PQ ~0.5081 (~100 nits red), 0 green, 0 blue in BT.2020.
        let scene_pq = [0.5081f32, 0.0, 0.0, 1.0];
        unsafe {
            cmds.ClearRenderTargetView(host.rtv(Some(&scene), None), &scene_pq, None);
            let ui_rtv = host.rtv(Some(&ui), None);
            // Premultiplied sRGB UI pixels: transparent, 50% white, 100% white.
            let ui_colors = [
                [0.0, 0.0, 0.0, 0.0],
                [0.5, 0.5, 0.5, 0.5],
                [1.0, 1.0, 1.0, 1.0],
            ];
            for (i, color) in ui_colors.iter().enumerate() {
                let rect = windows::Win32::Foundation::RECT {
                    left: i as i32,
                    right: i as i32 + 1,
                    top: 0,
                    bottom: 1,
                };
                cmds.ClearRenderTargetView(ui_rtv, color, Some(&[rect]));
            }
            cmds.ResourceBarrier(&[
                crate::host::transition(&scene, target, read),
                crate::host::transition(&ui, target, read),
            ]);
            compositor
                .record(
                    host,
                    0,
                    cmds,
                    [(&scene, hdr_fmt), (&ui, sdr_fmt)],
                    &output,
                    (3, 1),
                    (0, 0, 3, 1),
                    BlendMode::Hdr10SdrUi,
                )
                .unwrap();
            cmds.ResourceBarrier(&[crate::host::transition(
                &output,
                target,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            let (buffer, footprint) =
                crate::bench::read_back(&host.device, cmds, &output).unwrap();
            list.close();
            host.execute(&[&list]);
            host.device.GetDeviceRemovedReason().unwrap();
            let mut mapped = std::ptr::null_mut();
            buffer.Map(0, None, Some(&mut mapped)).unwrap();
            let start = mapped.cast::<u8>().add(footprint.Offset as usize);
            let raw: [u8; 12] = std::slice::from_raw_parts(start, 12).try_into().unwrap();
            buffer.Unmap(0, None);
            let unpack = |idx: usize| -> [u32; 3] {
                let v = u32::from_le_bytes(raw[idx * 4..idx * 4 + 4].try_into().unwrap());
                [v & 0x3ff, (v >> 10) & 0x3ff, (v >> 20) & 0x3ff]
            };
            let p0 = unpack(0); // transparent UI -> exact scene passthrough (~520, 0, 0)
            let p1 = unpack(1); // 50% white UI + 50% 100-nit red scene
            let p2 = unpack(2); // opaque SDR white -> ~203 nits PQ (~594, 594, 594)
            assert!(
                p0[0].abs_diff(520) <= 3 && p0[1] == 0 && p0[2] == 0,
                "transparent UI should preserve HDR10 scene: got {p0:?}"
            );
            // 100% SDR white at 203 nits -> PQ(203/10000) = 0.58069 * 1023 = 594.
            for ch in p2 {
                assert!(
                    ch.abs_diff(594) <= 6,
                    "opaque SDR white should map to ~203 nits PQ (~594/1023), got {p2:?}"
                );
            }
            // 50% SDR white (cov=1.0, a=0.5 -> ~101.5 nits white) + 50% of 100-nit red scene
            // -> R ≈ 151.5 nits (PQ ~0.550 -> ~563), G/B ≈ 101.5 nits (PQ ~0.509 -> ~521).
            assert!(
                p1[0] > p1[1] && p1[1].abs_diff(521) <= 10 && p1[0].abs_diff(563) <= 10,
                "half-opaque SDR white over HDR10 red scene unexpected: got {p1:?}"
            );
        }
    }
}
