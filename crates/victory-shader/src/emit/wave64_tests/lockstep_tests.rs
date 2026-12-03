use super::*;

fn spill_shader() -> HostShader {
    let mut native = independently_looping_waves(128);
    let StageIo::Cs(cs) = &mut native.io else { unreachable!() };
    cs.rsrc2 = (64 << 15) | (7 << 7) | (20 << 1);
    let group_offset = [0x8f17_8116u32, 0x8017_1517, 0x8f17_8117, 0x8017_1417, 0x8f17_8917, 0x4a0a_0a17];
    native.code.splice(16..16, group_offset.into_iter().flat_map(u32::to_le_bytes));
    let program = ir::build(&native.code, true, native.vgprs).unwrap();
    let bytes = crate::dxbc::build(&[]);
    let container = crate::Container::parse(&bytes).unwrap();
    let was = lower::TEST_HOST_WAVE.replace(Some(32));
    let shader = super::super::lds_lockstep(&container, &native, &program);
    lower::TEST_HOST_WAVE.set(was);
    let shader = shader.expect("a group with no free LDS");
    assert_eq!(shader.root_uavs, [super::super::SLOT_WAVE_SCRATCH]);
    shader
}

#[test]
fn full_lds_scratch_validates() {
    let mut shader = spill_shader();
    if let Ok(mut validator) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        validator.validate(&mut shader.dxil).expect("full LDS with UAV scratch");
    }
}

#[test]
#[ignore = "requires a wave32 D3D12 GPU"]
fn full_lds_scratch_isolated_on_gpu() {
    let _one = super::super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|err| err.into_inner());
    let shader = spill_shader();
    let host = Host::new(false).unwrap();
    let (root, pipeline) = host.compute_pipeline(&shader).unwrap();
    let mut constants = vec![0; shader.user_data_dwords() as usize];
    for word in &shader.user_data {
        constants[word.index as usize] = match word.root {
            RootType::Other(super::super::USER_GROUPS_X | super::super::USER_GROUPS_Y) => 2,
            _ => 0,
        };
    }
    let stride = super::super::WAVE_SCRATCH_BYTES / 4;
    let result = host.dispatch(&root, &pipeline, &Dispatch {
        roots: vec![(0, Root::Constants(constants)), (1, Root::Uav(1))],
        views: &[View::RawUav(8 * 128), View::RawUav(8 * stride)], samplers: &[], groups: [2, 2, 2],
    }).unwrap();
    for group in 0..8 {
        for lane in 0..128 {
            assert_eq!(result[0][group*128+lane], if lane < 64 { 64 } else { 129 }, "group {group}, lane {lane}");
        }
        let scratch = &result[1][group*stride as usize..];
        assert_eq!(scratch[4], 128, "group {group} allocated all four host halves");
        for index in [5,7] { assert!(scratch[index] > 0); assert_eq!(scratch[index],scratch[index+1]); }
    }
}

fn loop_shader(retire_after_first: bool) -> HostShader {
    let write = 0x36 << 26 | 0x0d << 18;
    let read = 0x36 << 26 | 0x36 << 18;
    let mut body = vec![0x340a_0082, 0x7e06_0280, write, 3 << 8 | 5, 0x3a04_00a0, 0x3404_0482, 0xbe92_0380];
    if retire_after_first {
        body.extend([0xbe90_0380, 0xbe8c_047e, 0x7d86_0010, 0xbe8e_246a, 0xbf88_0009]);
    } else {
        body.extend([0x7d86_0001, 0xbe8c_246a, 0xbf88_0008]);
    }
    body.extend([read, 3 << 24 | 5, 0x4a06_0681, write, 3 << 8 | 5]);
    if retire_after_first { body.push(0xbe90_0301); }
    body.extend([0x8012_8112, 0xbf0a_0012, if retire_after_first { 0xbf85_fff4 } else { 0xbf85_fff8 },
        0xbefe_040c, read, 3 << 24 | 2, 0xe070_1000, 0x8002_0305]);
    let mut native = native_of(&body, true, 64);
    let StageIo::Cs(cs) = &mut native.io else { unreachable!() };
    cs.rsrc2 |= 1 << 15;
    let program = ir::build(&native.code, true, native.vgprs).unwrap();
    let bytes = crate::dxbc::build(&[]);
    let container = crate::Container::parse(&bytes).unwrap();
    let was = lower::TEST_HOST_WAVE.replace(Some(32));
    let shader = super::super::lds_lockstep(&container, &native, &program);
    lower::TEST_HOST_WAVE.set(was);
    shader.expect("lockstep LDS loop")
}

#[test]
fn empty_half_loop_validates() {
    for retire in [false, true] {
        let mut shader = loop_shader(retire);
        if let Ok(mut validator) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
            validator.validate(&mut shader.dxil).unwrap();
        }
    }
}

#[test]
#[ignore = "requires a wave32 D3D12 GPU; reports dispatch timestamps"]
fn empty_half_loop_readback_and_timing() {
    let _one = super::super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|err| err.into_inner());
    let result = on_the_card_uav(&loop_shader(true), 32, [32, 32], 64).expect("wave32 device");
    for (lane, actual) in result.into_iter().enumerate() {
        assert_eq!(actual, if lane < 32 { 32 } else { 1 }, "retired half: lane {lane}");
    }
    let shader = loop_shader(false);
    let host = Host::new(false).unwrap();
    let (root, pipeline) = host.compute_pipeline(&shader).unwrap();
    for trips in [1, 32, 128] {
        let mut samples = [const { Vec::new() }; 3];
        for round in 0..12 {
            for index in 0..3 {
                let case = (round + index) % 3;
                let cutoff = [0, 32, 64][case];
                let mut constants = vec![0; shader.user_data_dwords() as usize];
                for word in &shader.user_data {
                    if word.root == RootType::Constants && word.slot == 0 && word.dword < 2 {
                        constants[word.index as usize] = [trips, cutoff][word.dword as usize];
                    }
                }
                let mut elapsed = std::time::Duration::ZERO;
                let result = host.dispatch_measured(&root, &pipeline, &Dispatch {
                    roots: vec![(0, Root::Constants(constants))], views: &[View::RawUav(64)],
                    samplers: &[], groups: [1, 1, 1],
                }, Some(&mut elapsed)).unwrap();
                for (lane, &actual) in result[0].iter().enumerate() {
                    let expected = if (lane as u32 ^ 32) >= cutoff { trips } else { 0 };
                    assert_eq!(actual, expected, "trips={trips} cutoff={cutoff} lane={lane}");
                }
                if round >= 3 { samples[case].push(elapsed); }
            }
        }
        for (case, times) in samples.iter_mut().enumerate() {
            times.sort_unstable();
            eprintln!("trips={trips} working halves={} median GPU {:?}", 2-case, times[times.len()/2]);
        }
    }
}
