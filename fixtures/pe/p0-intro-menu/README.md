# Authored intro and menu fixture

This original freestanding PE32+ guest tests a bounded scene transition through
the existing persistent-session interface. It records one guest graphics draw
per input. Four intro frames move a triangle. Subsequent inputs change a
two-item menu cursor; selection enters a simple camera-controlled scene.
The host supplies input values but does not supply image frames.

Input bits are `1` and `2` to change menu selection, `16` to select, and `4`
and `8` to move the scene camera. The guest consumes the session's Stop request,
destroys its graphics objects and exits with status zero.

Build with `fixtures/pe/p0-intro-menu/build.sh`. Run
`fixtures/pe/p0-intro-menu/build.sh --check` to compare a fresh build with the
checked-in executable. The build uses native ARM64 clang and lld-link to
produce an x86-64 guest PE, without a Windows SDK or an x86-64 host tool.

`cargo test --locked -p xenora-acceptance --test p0_intro_menu` checks the
reference backend. The native Metal test is ignored by default; run it with
`cargo test --locked -p xenora-acceptance --test p0_intro_menu
metal_guest_intro_menu_and_scene_pixels -- --include-ignored` on Apple Silicon.
The tests inspect actual frame pixels and draw counts as well as guest shutdown.

This fixture does not establish real-time timing, texture sampling, depth,
lighting, resource streaming, sustained 60-second operation, physical input,
general game execution or Xbox hardware behavior. Those remain separate P0
acceptance work.
