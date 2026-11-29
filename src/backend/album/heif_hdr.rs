//! In-process HDR AVIF/HEIF encoding through the libheif C API.
//!
//! `libheif-rs` exposes the nclx color profile but only a setter for color
//! primaries. HDR needs transfer, matrix and full-range as well, so this module
//! uses the small C surface directly instead of shelling out to `heif-enc`.

use std::ffi::CStr;
use std::os::raw::{c_char, c_int, c_void};
use std::ptr;

use libheif_sys as lh;

use crate::grade::HdrTransfer;

/// HEIF compression format for an HDR export.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HdrCodec {
    Av1,
    Hevc,
}

impl HdrCodec {
    fn compression(self) -> lh::heif_compression_format {
        match self {
            Self::Av1 => lh::heif_compression_format_heif_compression_AV1,
            Self::Hevc => lh::heif_compression_format_heif_compression_HEVC,
        }
    }
}

/// Whether libheif has an AV1 encoder available for HDR previews.
pub(crate) fn hdr_supported() -> bool {
    hdr_supported_for(HdrCodec::Av1)
}

pub(crate) fn hdr_supported_for(codec: HdrCodec) -> bool {
    unsafe { lh::heif_have_encoder_for_format(codec.compression()) != 0 }
}

/// Encode a display-referred linear RGB frame as a 10-bit Rec.2020 PQ/HLG
/// AVIF. `rgb` is interleaved RGB in display units where `1.0` is the
/// configured reference white.
pub(crate) fn encode_avif_hdr(
    width: u32,
    height: u32,
    rgb: &[f32],
    transfer: HdrTransfer,
    reference_white_nits: f32,
    quality: u8,
) -> Result<Vec<u8>, String> {
    encode_hdr(
        width,
        height,
        rgb,
        transfer,
        reference_white_nits,
        quality,
        HdrCodec::Av1,
    )
}

/// Encode a display-referred linear RGB frame as a 10-bit Rec.2020 PQ/HLG
/// AVIF or HEIF/HEIC.
pub(crate) fn encode_hdr(
    width: u32,
    height: u32,
    rgb: &[f32],
    transfer: HdrTransfer,
    reference_white_nits: f32,
    quality: u8,
    codec: HdrCodec,
) -> Result<Vec<u8>, String> {
    let expected = width as usize * height as usize * 3;
    if width == 0 || height == 0 || rgb.len() != expected {
        return Err("invalid HDR image dimensions".to_string());
    }
    if !hdr_supported_for(codec) {
        return Err("libheif has no HDR encoder for this format".to_string());
    }

    let mut context: *mut lh::heif_context = ptr::null_mut();
    let mut image: *mut lh::heif_image = ptr::null_mut();
    let mut encoder: *mut lh::heif_encoder = ptr::null_mut();
    let mut nclx: *mut lh::heif_color_profile_nclx = ptr::null_mut();
    let mut options: *mut lh::heif_encoding_options = ptr::null_mut();
    let mut handle: *mut lh::heif_image_handle = ptr::null_mut();

    let result = (|| unsafe {
        context = lh::heif_context_alloc();
        if context.is_null() {
            return Err("could not allocate libheif context".to_string());
        }
        check(lh::heif_context_get_encoder_for_format(
            context,
            codec.compression(),
            &mut encoder,
        ))?;
        check(lh::heif_encoder_set_lossy_quality(
            encoder,
            i32::from(quality.clamp(1, 100)),
        ))?;

        check(lh::heif_image_create(
            width as c_int,
            height as c_int,
            lh::heif_colorspace_heif_colorspace_RGB,
            lh::heif_chroma_heif_chroma_interleaved_RRGGBB_LE,
            &mut image,
        ))?;
        check(lh::heif_image_add_plane(
            image,
            lh::heif_channel_heif_channel_interleaved,
            width as c_int,
            height as c_int,
            10,
        ))?;

        let mut stride = 0;
        let data = lh::heif_image_get_plane(
            image,
            lh::heif_channel_heif_channel_interleaved,
            &mut stride,
        );
        if data.is_null() || stride < (width as usize * 6) as c_int {
            return Err("libheif returned an invalid HDR plane".to_string());
        }
        write_plane(
            data,
            stride,
            width,
            height,
            rgb,
            transfer,
            reference_white_nits,
        );

        nclx = lh::heif_nclx_color_profile_alloc();
        if nclx.is_null() {
            return Err("could not allocate libheif nclx profile".to_string());
        }
        check(lh::heif_nclx_color_profile_set_color_primaries(nclx, 9))?;
        check(lh::heif_nclx_color_profile_set_transfer_characteristics(
            nclx,
            match transfer {
                HdrTransfer::Pq => 16,
                HdrTransfer::Hlg => 18,
            },
        ))?;
        check(lh::heif_nclx_color_profile_set_matrix_coefficients(nclx, 9))?;
        (*nclx).full_range_flag = 1;
        check(lh::heif_image_set_nclx_color_profile(image, nclx))?;

        options = lh::heif_encoding_options_alloc();
        if options.is_null() {
            return Err("could not allocate libheif encoding options".to_string());
        }
        (*options).output_nclx_profile = nclx;
        check(lh::heif_context_encode_image(
            context,
            image,
            encoder,
            options,
            &mut handle,
        ))?;

        let mut bytes = Vec::new();
        let mut writer = lh::heif_writer {
            writer_api_version: 1,
            write: Some(write_callback),
        };
        check(lh::heif_context_write(
            context,
            &mut writer,
            &mut bytes as *mut Vec<u8> as *mut c_void,
        ))?;
        if bytes.is_empty() {
            return Err("libheif wrote an empty HDR AVIF".to_string());
        }
        Ok(bytes)
    })();

    unsafe {
        if !handle.is_null() {
            lh::heif_image_handle_release(handle);
        }
        if !options.is_null() {
            lh::heif_encoding_options_free(options);
        }
        if !nclx.is_null() {
            lh::heif_nclx_color_profile_free(nclx);
        }
        if !encoder.is_null() {
            lh::heif_encoder_release(encoder);
        }
        if !image.is_null() {
            lh::heif_image_release(image);
        }
        if !context.is_null() {
            lh::heif_context_free(context);
        }
    }
    result
}

unsafe fn write_plane(
    data: *mut u8,
    stride: c_int,
    width: u32,
    height: u32,
    rgb: &[f32],
    transfer: HdrTransfer,
    reference_white_nits: f32,
) {
    unsafe {
        for y in 0..height as usize {
            let row = data.add(y * stride as usize);
            for x in 0..width as usize {
                let src = (y * width as usize + x) * 3;
                let offset = x * 6;
                for channel in 0..3 {
                    let encoded = match transfer {
                        HdrTransfer::Pq => display_to_pq(rgb[src + channel], reference_white_nits),
                        HdrTransfer::Hlg => {
                            display_to_hlg(rgb[src + channel], reference_white_nits)
                        }
                    };
                    let value = (encoded.clamp(0.0, 1.0) * 1023.0).round() as u16;
                    std::ptr::copy_nonoverlapping(
                        value.to_le_bytes().as_ptr(),
                        row.add(offset + channel * 2),
                        2,
                    );
                }
            }
        }
    }
}

unsafe extern "C" fn write_callback(
    _context: *mut lh::heif_context,
    data: *const c_void,
    size: usize,
    userdata: *mut c_void,
) -> lh::heif_error {
    unsafe {
        let bytes = &mut *(userdata as *mut Vec<u8>);
        if !data.is_null() && size > 0 {
            bytes.extend_from_slice(std::slice::from_raw_parts(data as *const u8, size));
        }
    }
    lh::heif_error {
        code: lh::heif_error_code_heif_error_Ok,
        subcode: 0,
        message: ptr::null(),
    }
}

fn check(error: lh::heif_error) -> Result<(), String> {
    if error.code == lh::heif_error_code_heif_error_Ok {
        return Ok(());
    }
    let message = if error.message.is_null() {
        "libheif error".to_string()
    } else {
        unsafe { CStr::from_ptr(error.message as *const c_char) }
            .to_string_lossy()
            .into_owned()
    };
    Err(format!("libheif: {message}"))
}

fn display_to_pq(value: f32, reference_white_nits: f32) -> f32 {
    const M1: f32 = 2610.0 / 16384.0;
    const M2: f32 = 2523.0 / 32.0;
    const C1: f32 = 3424.0 / 4096.0;
    const C2: f32 = 2413.0 / 128.0;
    const C3: f32 = 2392.0 / 128.0;
    let l = (value.max(0.0) * reference_white_nits / 10000.0).powf(M1);
    ((C1 + C2 * l) / (1.0 + C3 * l)).powf(M2)
}

fn display_to_hlg(value: f32, reference_white_nits: f32) -> f32 {
    const A: f32 = 0.17883277;
    const B: f32 = 1.0 - 4.0 * A;
    let c = 0.5 - A * (4.0 * A).ln();
    let l = (value.max(0.0) * reference_white_nits / 1000.0).min(1.0);
    if l <= 1.0 / 12.0 {
        (3.0 * l).sqrt()
    } else {
        A * (12.0 * l - B).ln() + c
    }
}

#[cfg(test)]
mod tests {
    use super::encode_avif_hdr;
    use crate::grade::HdrTransfer;

    #[test]
    fn rejects_invalid_dimensions() {
        let error = encode_avif_hdr(2, 2, &[0.0; 11], HdrTransfer::Pq, 203.0, 90)
            .expect_err("short RGB buffers must be rejected");
        assert!(error.contains("dimensions"));
    }

    #[test]
    #[ignore = "requires a libheif AV1 encoder"]
    fn encodes_hdr_avif() {
        let rgb = vec![0.2f32; 16 * 16 * 3];
        let bytes = encode_avif_hdr(16, 16, &rgb, HdrTransfer::Pq, 203.0, 90).unwrap();
        assert!(!bytes.is_empty());
    }
}
