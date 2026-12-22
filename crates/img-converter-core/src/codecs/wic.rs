use crate::decoded::{DecodedImage, PixelFormat};
use img_converter_common::{ConversionError, DecodeLimits, ImageFormat, WindowsCodec};
use windows::Win32::Foundation::{
    WINCODEC_ERR_COMPONENTINITIALIZEFAILURE, WINCODEC_ERR_COMPONENTNOTFOUND,
};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;

/// The optional Windows codec that decodes `format`, if any.
fn optional_codec(format: ImageFormat) -> Option<WindowsCodec> {
    match format {
        ImageFormat::Avif => Some(WindowsCodec::Av1),
        ImageFormat::Heic => Some(WindowsCodec::Heif),
        ImageFormat::Raw => Some(WindowsCodec::Raw),
        _ => None,
    }
}

/// Decodes image data with the Windows Imaging Component (WIC).
pub fn decode_wic(
    bytes: &[u8],
    limits: &DecodeLimits,
    target_format: ImageFormat,
) -> Result<DecodedImage, ConversionError> {
    limits
        .check_file_size(bytes.len() as u64)
        .map_err(ConversionError::LimitExceeded)?;

    let failed = |step: &'static str| {
        move |e: windows::core::Error| {
            ConversionError::DecodeError(format!("WIC {step} failed: {e}"))
        }
    };

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(failed("CoCreateInstance"))?;
        let stream = factory.CreateStream().map_err(failed("CreateStream"))?;
        stream
            .InitializeFromMemory(bytes)
            .map_err(failed("InitializeFromMemory"))?;

        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .map_err(|e| match (e.code(), optional_codec(target_format)) {
                // No installed decoder recognizes the data: not a valid file of
                // this format, or its codec is missing (callers check that).
                (WINCODEC_ERR_COMPONENTNOTFOUND, _) => ConversionError::CorruptFile(format!(
                    "no Windows decoder recognizes the file ({e})"
                )),
                // The decoder is registered but a codec it needs is missing
                // (e.g. the HEIF extension's AVIF decoder without AV1).
                (WINCODEC_ERR_COMPONENTINITIALIZEFAILURE, Some(codec)) => {
                    ConversionError::MissingCodec(
                        codec,
                        format!("WIC CreateDecoderFromStream failed: {e}"),
                    )
                }
                _ => failed("CreateDecoderFromStream")(e),
            })?;

        let frame = decoder.GetFrame(0).map_err(failed("GetFrame"))?;

        let mut width = 0;
        let mut height = 0;
        frame
            .GetSize(&mut width, &mut height)
            .map_err(failed("GetSize"))?;

        limits
            .check_dimensions(width, height)
            .map_err(ConversionError::LimitExceeded)?;

        let converter = factory
            .CreateFormatConverter()
            .map_err(failed("CreateFormatConverter"))?;

        converter
            .Initialize(
                &frame,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .map_err(failed("FormatConverter Initialize"))?;

        let stride = width * 4;
        let buffer_size = stride as u64 * height as u64;

        limits
            .check_memory_bytes(buffer_size)
            .map_err(ConversionError::LimitExceeded)?;

        let mut rgba_buffer = vec![0u8; buffer_size as usize];
        converter
            .CopyPixels(std::ptr::null(), stride, &mut rgba_buffer)
            .map_err(failed("CopyPixels"))?;

        Ok(DecodedImage::new(
            width,
            height,
            PixelFormat::Rgba8,
            rgba_buffer,
            target_format,
        ))
    }
}
