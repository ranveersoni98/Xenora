// SPDX-License-Identifier: GPL-3.0-or-later
//! Original PE32+ witness for the desktop d3d12.dll runtime slice: device,
//! command objects, barriers, DXBC compute dispatch, fence/event sync and
//! negative diagnostics, on the interpreter and the ARM64 DBT.

use std::sync::Arc;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{
    StartupLayout, run_synthetic_startup_interpreted_scheduled, run_synthetic_startup_scheduled,
};
use xenora_loader::{ExitReason, ImportRegistry};

const GUEST: &[u8] = include_bytes!("../../../fixtures/pe/d3d12-runtime/witness.exe");

#[derive(Clone, Copy)]
enum Engine {
    Interpreter,
    Dbt,
}

fn verify(engine: Engine, quantum: usize) {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut imports = ImportRegistry::new();
    register_standard_services(&mut imports, Arc::clone(&state));
    let layout = StartupLayout {
        image_base: 0x1_4000_0000,
        stack_top: 0x2_0001_0000,
        tls_base: 0x3_0000_0000,
    };
    let outcome = match engine {
        Engine::Interpreter => run_synthetic_startup_interpreted_scheduled(
            GUEST,
            layout,
            imports,
            Arc::clone(&state),
            8_000_000,
            quantum,
            |_| {},
        ),
        Engine::Dbt => run_synthetic_startup_scheduled(
            GUEST,
            layout,
            imports,
            Arc::clone(&state),
            8_000_000,
            quantum,
            |_| {},
        ),
    }
    .expect("start D3D12 guest");
    assert_eq!(
        outcome.execution.exit_reason,
        ExitReason::ProcessExit(66),
        "witness must reach its final verification (line-numbered exits otherwise)"
    );
    assert_eq!(state.exit_status(), Some(66));

    // Frame eleven publishes exactly two flip-model presents: buffer zero
    // cleared to opaque red, buffer one to opaque green. The canonical
    // RGBA8 pixels must match exactly — presentation through the d3d12
    // queue, the surface-backed render-target bridge and the clear
    // writeback are all load-bearing in this comparison.
    {
        let graphics = state.graphics.lock().unwrap();
        assert_eq!(
            graphics.dxgi_total_presented_frames(),
            2,
            "exactly the two witness presents must be recorded"
        );
        let frames: Vec<_> = graphics.dxgi_presented_frames().iter().collect();
        assert_eq!(frames.len(), 2);
        let expectations: [[u8; 4]; 2] = [[255, 0, 0, 255], [0, 255, 0, 255]];
        for (index, frame) in frames.iter().enumerate() {
            assert_eq!((frame.width, frame.height), (64, 64), "present extent");
            assert_eq!(frame.format, 28, "RGBA8 present format");
            assert_eq!(frame.sequence, index as u64 + 1, "present sequence");
            assert_eq!(frame.pixels.len(), 64 * 64 * 4);
            let expected = expectations[index];
            for (pixel, bytes) in frame.pixels.as_chunks::<4>().0.iter().enumerate() {
                assert_eq!(
                    *bytes, expected,
                    "frame {index} pixel {pixel} must be the exact clear color"
                );
            }
        }
    }
}

#[test]
fn d3d12_dxbc_interpreter() {
    for quantum in [1, 64] {
        verify(Engine::Interpreter, quantum);
    }
}

#[test]
fn d3d12_dxbc_dbt() {
    for quantum in [1, 64] {
        verify(Engine::Dbt, quantum);
    }
}

#[cfg(feature = "gpu-tests")]
#[path = "../../cli/src/d3d11_metal_backend.rs"]
mod d3d11_metal_backend;

/// Native Metal execution: every dispatch and draw of the witness runs
/// on the GPU through the shared service-agnostic handler, validated
/// against the CPU reference inside the runtime before committing.
#[cfg(feature = "gpu-tests")]
#[test]
fn d3d12_dxbc_native_metal() {
    use xenora_loader::graphics::GraphicsError;
    use xenora_loader::graphics::dxgi::DxgiPresentRequest;
    use xenora_loader::services::d3d12;
    use xenora_metal::{NativeCompute, presentation::MetalGuestPresenter};
    let gpu = Arc::new(NativeCompute::new().expect("native Metal device"));
    eprintln!("D3D12 DXBC witness on {}", gpu.device_name());
    for engine in [Engine::Interpreter, Engine::Dbt] {
        for quantum in [1, 64] {
            let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
            d3d12::set_backend(&state, d3d11_metal_backend::handler(Arc::clone(&gpu)));
            let presenter =
                MetalGuestPresenter::new(Arc::clone(&gpu)).expect("native Metal presenter");
            state
                .graphics
                .lock()
                .unwrap()
                .set_dxgi_present_backend(move |request| {
                    match request {
                        DxgiPresentRequest::Present(frame) => presenter
                            .present(frame.swapchain, frame.width, frame.height, &frame.pixels)
                            .map(Some),
                        DxgiPresentRequest::Release(chain) => {
                            presenter.release(chain).map(|()| None)
                        }
                    }
                    .map_err(|error| GraphicsError::BackendError(error.to_string()))
                });
            verify_with_state(state, engine, quantum);
        }
    }
}

#[cfg(feature = "gpu-tests")]
fn verify_with_state(state: Arc<ServicesState>, engine: Engine, quantum: usize) {
    let mut imports = ImportRegistry::new();
    register_standard_services(&mut imports, Arc::clone(&state));
    let layout = StartupLayout {
        image_base: 0x1_4000_0000,
        stack_top: 0x2_0001_0000,
        tls_base: 0x3_0000_0000,
    };
    let outcome = match engine {
        Engine::Interpreter => run_synthetic_startup_interpreted_scheduled(
            GUEST,
            layout,
            imports,
            Arc::clone(&state),
            8_000_000,
            quantum,
            |_| {},
        ),
        Engine::Dbt => run_synthetic_startup_scheduled(
            GUEST,
            layout,
            imports,
            Arc::clone(&state),
            8_000_000,
            quantum,
            |_| {},
        ),
    }
    .expect("start D3D12 guest");
    assert_eq!(
        outcome.execution.exit_reason,
        ExitReason::ProcessExit(66),
        "witness must reach its final verification (line-numbered exits otherwise)"
    );
    assert_eq!(state.exit_status(), Some(66));
}
