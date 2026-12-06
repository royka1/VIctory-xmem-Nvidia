//! Inline ray queries ([`Shader::ray_query_opaque`], [`Shader::rtas_handle`]):
//! the DXIL they make passes the validator, with the structure declared as
//! the HLSL compiler declares one.

use super::bitcode::{Attr, Term};
use super::shader::{SLOT_RTAS, Shader, is_rtas_slot};
use super::validator::Validator;

/// RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH.
const OPAQUE_FIRST_HIT: u32 = 0x1 | 0x4;

/// A compute program of one thread: a ray down the z axis against
/// `t<SLOT_RTAS + k>` of each structure in `views`, and each hit and t
/// stored to the root UAV `u0`.
fn traced(views: &[u8]) -> Vec<u8> {
    traced_through(views, |s, k| s.rtas_handle(SLOT_RTAS + k))
}

fn traced_through(
    views: &[u8],
    structure_of: impl Fn(&mut Shader, u8) -> super::bitcode::V,
) -> Vec<u8> {
    let mut s = Shader::new(false);
    s.threads = Some([1, 1, 1]);
    let out = s.root_uav_handle(0);
    let mut c = s.entry;
    for (n, &k) in views.iter().enumerate() {
        let structure = structure_of(&mut s, k);
        let f = |s: &mut Shader, v: f32| s.m.f32(v.to_bits());
        let origin = [f(&mut s, 0.0), f(&mut s, 0.0), f(&mut s, -10.0)];
        let direction = [f(&mut s, 0.0), f(&mut s, 0.0), f(&mut s, 1.0)];
        let (tmin, tmax) = (f(&mut s, 0.0), f(&mut s, 100.0));
        let (done, hit, t) = s.ray_query_opaque(
            c,
            structure,
            OPAQUE_FIRST_HIT,
            0x40,
            origin,
            tmin,
            direction,
            tmax,
        );
        let (one, zero) = (s.m.i32(1), s.m.i32(0));
        let hit = s.m.select(done, hit, one, zero);
        let t = s.m.cast(done, super::bitcode::Cast::Bitcast, t, s.t.i32);
        let (iu, mask, align) = (s.m.undef(s.t.i32), s.m.i8(3), s.m.i32(4));
        let at = s.m.i32(8 * n as u32);
        let void = s.t.void;
        s.op(
            done,
            "rawBufferStore.i32",
            Attr::NoUnwind,
            void,
            140,
            &[out, at, iu, hit, t, iu, iu, mask, align],
        );
        c = done;
    }
    s.m.terminate(c, Term::Ret);
    s.finish()
}

fn validator() -> Validator {
    Validator::load(Validator::default_path().as_deref())
        .expect("dxil.dll (VICTORY_DXIL) is needed to check ray queries")
}

#[test]
fn structures_are_the_four_slots_from_248() {
    assert!(!is_rtas_slot(247));
    assert!((248..252).all(is_rtas_slot));
    assert!(!is_rtas_slot(252) && !is_rtas_slot(super::shader::SLOT_FAULTS));
}

#[test]
fn an_opaque_ray_query_validates() {
    let mut dxil = traced(&[0]);
    validator()
        .validate(&mut dxil)
        .expect("DXIL validation failed");
}

#[test]
fn two_structures_are_two_root_views() {
    let mut dxil = traced(&[0, 1]);
    validator()
        .validate(&mut dxil)
        .expect("DXIL validation failed");
}

/// The validator does look: a raw buffer traced against is refused.
#[test]
fn a_raw_buffer_is_no_structure() {
    let mut dxil = traced_through(&[0], |s, _| s.root_srv_handle(10));
    assert!(validator().validate(&mut dxil).is_err());
}

/// On the GPU (hardware with Raytracing tier 1.1; built only when asked:
/// `--ignored`): one triangle at z = 0 around the z axis, under three top
/// levels of one instance each, traced with the ray of [`traced`] (from
/// z = -10 along +z, mask 0x40):
/// - moved to z = 2 with mask 0xFF: a hit at t = 12;
/// - moved aside (x = 5): a miss;
/// - in place but with mask 0x01: a miss, the masks share no bit.
#[test]
#[ignore = "builds ray-tracing structures on the GPU"]
fn the_query_hits_misses_and_masks_on_hardware() {
    use super::HostShader;
    use super::host::Host;
    use crate::native::HwStage;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::core::Interface;

    let Ok(host) = Host::new(false) else {
        eprintln!("no hardware device: skipped");
        return;
    };
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
    // SAFETY: a correctly sized output for the feature query.
    let asked = unsafe {
        host.device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS5,
            (&raw mut options).cast(),
            size_of_val(&options) as u32,
        )
    };
    if asked.is_err() || options.RaytracingTier.0 < D3D12_RAYTRACING_TIER_1_1.0 {
        eprintln!("no Raytracing tier 1.1: skipped");
        return;
    }
    let cs = HostShader {
        stage: HwStage::Cs,
        dxil: traced(&[0, 1, 2]),
        user_data: Vec::new(),
        samplers: Vec::new(),
        static_samplers: Vec::new(),
        root_cbvs: Vec::new(),
        root_srvs: vec![SLOT_RTAS, SLOT_RTAS + 1, SLOT_RTAS + 2],
        root_uavs: vec![0],
        root_indexed_views: Vec::new(),
        half_views: Vec::new(),
    };
    // Root parameters: user data, then u0, then t248..t250.
    let (root, pso) = host.compute_pipeline(&cs).expect("pipeline");
    let dev: ID3D12Device5 = host.device.cast().unwrap();
    let e = |e: windows::core::Error| e.to_string();
    // SAFETY: D3D12 calls with descriptions that outlive them; every
    // resource lives until the fence says the GPU is done.
    let run = || -> Result<Vec<u32>, String> {
        unsafe {
            let buffer = |size: u64, heap: D3D12_HEAP_TYPE, state| {
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: size,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    Flags: if heap == D3D12_HEAP_TYPE_DEFAULT {
                        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
                    } else {
                        D3D12_RESOURCE_FLAG_NONE
                    },
                    ..Default::default()
                };
                let props = D3D12_HEAP_PROPERTIES {
                    Type: heap,
                    ..Default::default()
                };
                let mut r: Option<ID3D12Resource> = None;
                dev.CreateCommittedResource(
                    &props,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    state,
                    None,
                    &mut r,
                )
                .map_err(e)?;
                r.ok_or_else(|| "no buffer".to_string())
            };
            let fill = |r: &ID3D12Resource, bytes: &[u8]| -> Result<(), String> {
                let mut p = std::ptr::null_mut();
                r.Map(0, None, Some(&mut p)).map_err(e)?;
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.cast::<u8>(), bytes.len());
                r.Unmap(0, None);
                Ok(())
            };
            let upload = D3D12_HEAP_TYPE_UPLOAD;
            let read = D3D12_RESOURCE_STATE_GENERIC_READ;
            let structure = D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE;
            let gpu = D3D12_HEAP_TYPE_DEFAULT;
            let uav = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
            let floats = |v: &[f32]| v.iter().flat_map(|f| f.to_le_bytes()).collect::<Vec<u8>>();

            let vertices = buffer(36, upload, read)?;
            fill(
                &vertices,
                &floats(&[-1.0, -1.0, 0.0, 1.0, -1.0, 0.0, 0.0, 1.0, 0.0]),
            )?;
            let geometry = D3D12_RAYTRACING_GEOMETRY_DESC {
                Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE,
                Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                    Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                        VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                        VertexCount: 3,
                        VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                            StartAddress: vertices.GetGPUVirtualAddress(),
                            StrideInBytes: 12,
                        },
                        ..Default::default()
                    },
                },
            };
            let bottom_inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
                Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_NONE,
                NumDescs: 1,
                DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                    pGeometryDescs: &raw const geometry,
                },
            };
            let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
            dev.GetRaytracingAccelerationStructurePrebuildInfo(&bottom_inputs, &mut info);
            let bottom = buffer(info.ResultDataMaxSizeInBytes, gpu, structure)?;
            let mut scratch_size = info.ScratchDataSizeInBytes;

            // Three instances of 64 bytes: a 3x4 row-major transform, then
            // id | mask << 24, contribution | flags << 24, and the bottom level.
            let instance = |x: f32, z: f32, mask: u32| {
                let mut b = floats(&[1.0, 0.0, 0.0, x, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, z]);
                b.extend((mask << 24).to_le_bytes());
                b.extend(0u32.to_le_bytes());
                b.extend(bottom.GetGPUVirtualAddress().to_le_bytes());
                b
            };
            let instances = buffer(192, upload, read)?;
            let mut bytes = instance(0.0, 2.0, 0xFF);
            bytes.extend(instance(5.0, 0.0, 0xFF));
            bytes.extend(instance(0.0, 0.0, 0x01));
            fill(&instances, &bytes)?;
            let top_inputs = |n: u64| D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
                Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_NONE,
                NumDescs: 1,
                DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                    InstanceDescs: instances.GetGPUVirtualAddress() + 64 * n,
                },
            };
            dev.GetRaytracingAccelerationStructurePrebuildInfo(&top_inputs(0), &mut info);
            let tops = (0..3)
                .map(|_| buffer(info.ResultDataMaxSizeInBytes, gpu, structure))
                .collect::<Result<Vec<_>, _>>()?;
            scratch_size = scratch_size.max(info.ScratchDataSizeInBytes);
            let scratch = buffer(scratch_size.max(256), gpu, uav)?;
            let out = buffer(24, gpu, uav)?;
            let back = buffer(24, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST)?;

            let queue: ID3D12CommandQueue = dev
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .map_err(e)?;
            let alloc: ID3D12CommandAllocator = dev
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .map_err(e)?;
            let list: ID3D12GraphicsCommandList4 = dev
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &pso)
                .map_err(e)?;
            let uav_barrier = || {
                list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    ..Default::default()
                }]);
            };
            let build = |dest: &ID3D12Resource, inputs| {
                let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                    DestAccelerationStructureData: dest.GetGPUVirtualAddress(),
                    Inputs: inputs,
                    SourceAccelerationStructureData: 0,
                    ScratchAccelerationStructureData: scratch.GetGPUVirtualAddress(),
                };
                list.BuildRaytracingAccelerationStructure(&desc, None);
                // (The next build reuses the scratch; the dispatch reads dest.)
                uav_barrier();
            };
            build(&bottom, bottom_inputs);
            for (n, top) in tops.iter().enumerate() {
                build(top, top_inputs(n as u64));
            }
            list.SetComputeRootSignature(&root);
            list.SetComputeRoot32BitConstant(0, 0, 0);
            list.SetComputeRootUnorderedAccessView(1, out.GetGPUVirtualAddress());
            for (n, top) in tops.iter().enumerate() {
                list.SetComputeRootShaderResourceView(2 + n as u32, top.GetGPUVirtualAddress());
            }
            list.Dispatch(1, 1, 1);
            list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::transmute_copy(&out),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: uav,
                        StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                    }),
                },
                ..Default::default()
            }]);
            list.CopyBufferRegion(&back, 0, &out, 0, 24);
            list.Close().map_err(e)?;
            queue.ExecuteCommandLists(&[Some(list.cast().map_err(e)?)]);
            let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(e)?;
            queue.Signal(&fence, 1).map_err(e)?;
            while fence.GetCompletedValue() < 1 {
                dev.GetDeviceRemovedReason().map_err(e)?;
                std::thread::yield_now();
            }
            let mut p = std::ptr::null_mut();
            back.Map(0, None, Some(&mut p)).map_err(e)?;
            let words = std::slice::from_raw_parts(p.cast::<u32>(), 6).to_vec();
            back.Unmap(0, None);
            Ok(words)
        }
    };
    let words = run().expect("the query ran");
    let ts: Vec<f32> = [1, 3, 5]
        .iter()
        .map(|&i| f32::from_bits(words[i]))
        .collect();
    assert_eq!(
        [words[0], words[2], words[4]],
        [1, 0, 0],
        "hit, aside, masked"
    );
    assert!((ts[0] - 12.0).abs() < 1e-4, "t {}", ts[0]);
    assert_eq!(&ts[1..], &[0.0, 0.0]);
}

/// The kinds of user data that name structure views are no other kind's,
/// nor the high half (`+ 1`) of a 64-bit one's.
#[test]
fn structure_kinds_are_their_own() {
    use super::shader::*;
    let taken = [
        USER_MEMORY_BASE,
        USER_VIEW_ADDRESS,
        USER_VIEW_ADDRESS + 1,
        USER_VIEW_BIAS,
        USER_ROOT_ADDRESS,
        USER_ROOT_ADDRESS + 1,
        USER_DISPATCH_THREADS_X,
        USER_RECORDS,
        USER_VIEW_HEAP_START,
        USER_SAMPLER_HEAP_START,
    ];
    for k in 0..u32::from(super::shader::RTAS_VIEWS) {
        assert!(!taken.contains(&(USER_RTAS + k)), "{:#x}", USER_RTAS + k);
    }
}
