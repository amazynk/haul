//! The software fallback for a window whose surface the GPU renderer can't make, with the failure
//! injected (no GPU or display needed). Its own process: the renderer state is global.

#![allow(clippy::unwrap_used)]

use haul_ui::{MainWindow, software_fallback_needed, testing};

#[test]
fn a_window_the_gpu_cant_draw_falls_back_to_software() {
    i_slint_backend_testing::init_no_event_loop();
    let (client, _server) = haul_ipc::channel();
    let main = MainWindow::new(client).unwrap();

    // Drawing in software already: a failure is just an error, with nothing to fall back to.
    testing::fail_next_surface();
    assert!(main.show().is_err());
    assert!(!software_fallback_needed());
    main.show().unwrap();
    main.hide().unwrap();

    // On the GPU renderer, a surface that can't be made asks for software, once.
    testing::pretend_gpu_renderer();
    testing::fail_next_surface();
    assert!(main.show().is_err());
    assert!(software_fallback_needed());
    testing::fail_next_surface();
    assert!(main.show().is_err());
    assert!(software_fallback_needed(), "still asked for");
}
