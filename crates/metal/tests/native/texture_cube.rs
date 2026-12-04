// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_metal::{CUBE_FACE_COUNT, MetalRgba8CubeTexture, Rgba8CubeFace};

use super::{context, native};

const FACE_COLORS: [[u8; 4]; CUBE_FACE_COUNT] = [
    [230, 10, 20, 255],
    [20, 230, 30, 255],
    [30, 40, 230, 255],
    [240, 230, 20, 255],
    [230, 20, 240, 255],
    [20, 230, 240, 255],
];

fn face_bytes(size: usize, color: [u8; 4]) -> Vec<u8> {
    color.repeat(size * size)
}

fn packed_faces(
    size: usize,
    bytes: &[Vec<u8>; CUBE_FACE_COUNT],
) -> [Rgba8CubeFace<'_>; CUBE_FACE_COUNT] {
    // Deliberately supply descriptors out of slice order; identity is carried
    // by the face field rather than their position in this array.
    std::array::from_fn(|index| {
        let face = CUBE_FACE_COUNT - 1 - index;
        Rgba8CubeFace::new_packed(face, size, &bytes[face])
    })
}

#[test]
fn cube_faces_upload_in_metal_slice_order_and_sample_by_direction() {
    let metal = context();
    let size = 4;
    let bytes: [Vec<u8>; CUBE_FACE_COUNT] =
        std::array::from_fn(|face| face_bytes(size, FACE_COLORS[face]));
    let faces = packed_faces(size, &bytes);
    let texture = native(MetalRgba8CubeTexture::upload(metal.device(), size, &faces));
    assert_eq!(texture.size(), size);

    let directions = [
        [1.0, 0.0, 0.0],
        [-1.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, -1.0, 0.0],
        [0.0, 0.0, 1.0],
        [0.0, 0.0, -1.0],
        [4.0, 0.2, -0.1],
        [-4.0, 0.2, -0.1],
        [0.2, 4.0, -0.1],
        [0.2, -4.0, -0.1],
        [0.2, 0.1, 4.0],
        [0.2, 0.1, -4.0],
    ];
    let sampled = native(metal.probe_rgba8_cube(&texture, &directions));
    assert_eq!(sampled.len(), directions.len());
    assert_eq!(&sampled[..6], &FACE_COLORS);
    assert_eq!(&sampled[6..], &FACE_COLORS);
}

#[test]
fn cube_validation_rejects_bad_faces_and_probe_bounds_before_encoding() {
    let metal = context();
    assert!(MetalRgba8CubeTexture::allocate(metal.device(), 0).is_err());

    let size = 2;
    let bytes: [Vec<u8>; CUBE_FACE_COUNT] =
        std::array::from_fn(|face| face_bytes(size, FACE_COLORS[face]));
    let mut faces = packed_faces(size, &bytes);
    faces[0].face = 6;
    let error = MetalRgba8CubeTexture::upload(metal.device(), size, &faces).unwrap_err();
    assert_eq!(error.operation, "cubemap face");

    let mut faces = packed_faces(size, &bytes);
    faces[1].bytes = &faces[1].bytes[..faces[1].bytes.len() - 1];
    let error = MetalRgba8CubeTexture::upload(metal.device(), size, &faces).unwrap_err();
    assert_eq!(error.operation, "cubemap face");

    let mut faces = packed_faces(size, &bytes);
    faces[1].face = faces[0].face;
    let error = MetalRgba8CubeTexture::upload(metal.device(), size, &faces).unwrap_err();
    assert_eq!(error.operation, "cubemap face");

    let faces = packed_faces(size, &bytes);
    let texture = native(MetalRgba8CubeTexture::upload(metal.device(), size, &faces));
    assert!(metal.probe_rgba8_cube(&texture, &[]).is_err());
    assert!(
        metal
            .probe_rgba8_cube(&texture, &[[0.0, 0.0, 0.0]])
            .is_err()
    );
    assert!(
        metal
            .probe_rgba8_cube(&texture, &[[f32::NAN, 0.0, 0.0]])
            .is_err()
    );
}
