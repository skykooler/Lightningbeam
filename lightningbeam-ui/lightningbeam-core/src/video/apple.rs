//! Shrinks, converts and turns the frames of Apple's video hardware with that hardware, which is many times
//! faster than copying 4K frames out first. It also maps HDR videos to ordinary colors.

use std::ffi::c_void;
use std::ptr::{null, null_mut};

type Ref = *mut c_void;
type Const = *const c_void;

#[repr(C)]
struct ImageBuffer {
    data: *mut u8,
    height: usize,
    width: usize,
    row_bytes: usize,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFDictionaryCreate(a: Const, keys: *const Const, values: *const Const, n: isize, k: Const, v: Const) -> Ref;
    fn CFRelease(object: Const);
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    static kCVPixelBufferIOSurfacePropertiesKey: Const;
    static kCVImageBufferColorPrimaries_ITU_R_709_2: Const;
    static kCVImageBufferTransferFunction_ITU_R_709_2: Const;
    static kCVImageBufferYCbCrMatrix_ITU_R_709_2: Const;
    fn CVPixelBufferCreate(a: Const, w: usize, h: usize, format: u32, attributes: Const, out: *mut Ref) -> i32;
    fn CVPixelBufferLockBaseAddress(buffer: Ref, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(buffer: Ref, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(buffer: Ref) -> *mut u8;
    fn CVPixelBufferGetBytesPerRow(buffer: Ref) -> usize;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    static kVTPixelTransferPropertyKey_DestinationColorPrimaries: Const;
    static kVTPixelTransferPropertyKey_DestinationTransferFunction: Const;
    static kVTPixelTransferPropertyKey_DestinationYCbCrMatrix: Const;
    fn VTPixelTransferSessionCreate(a: Const, out: *mut Ref) -> i32;
    fn VTPixelTransferSessionTransferImage(session: Ref, source: Ref, destination: Ref) -> i32;
    fn VTPixelTransferSessionInvalidate(session: Ref);
    fn VTSessionSetProperty(session: Ref, key: Const, value: Const) -> i32;
}

#[link(name = "Accelerate", kind = "framework")]
unsafe extern "C" {
    fn vImageRotate90_ARGB8888(src: *const ImageBuffer, dst: *const ImageBuffer, turns: u8, back: *const u8, flags: u32) -> isize;
    fn vImagePermuteChannels_ARGB8888(src: *const ImageBuffer, dst: *const ImageBuffer, map: *const u8, flags: u32) -> isize;
}

const BGRA: u32 = u32::from_be_bytes(*b"BGRA");
const READ_ONLY: u64 = 1;

/// Converts frames to one size
pub struct Converter {
    session: Ref,
    /// Holds the converted frame until it's copied out
    buffer: Ref,
    width: usize,
    height: usize,
}

// SAFETY: neither object is tied to a thread, and using them takes `&mut self`
unsafe impl Send for Converter {}

impl Converter {
    /// For frames of this size, before they're turned
    pub fn new(width: u32, height: u32) -> Result<Self, String> {
        let mut converter = Self { session: null_mut(), buffer: null_mut(), width: width as usize, height: height as usize };
        // SAFETY: plain calls with valid arguments. The dictionaries keep what's in them, as the buffer does
        // its attributes, and `drop` releases the rest.
        unsafe {
            let dictionary = |keys: &[Const], values: &[Const]| {
                CFDictionaryCreate(
                    null(),
                    keys.as_ptr(),
                    values.as_ptr(),
                    keys.len() as isize,
                    &raw const kCFTypeDictionaryKeyCallBacks,
                    &raw const kCFTypeDictionaryValueCallBacks,
                )
            };
            let surface = dictionary(&[], &[]);
            let attributes = dictionary(&[kCVPixelBufferIOSurfacePropertiesKey], &[surface]);
            let made = CVPixelBufferCreate(null(), converter.width, converter.height, BGRA, attributes, &mut converter.buffer);
            CFRelease(attributes);
            CFRelease(surface);
            check("CVPixelBufferCreate", made)?;

            check("VTPixelTransferSessionCreate", VTPixelTransferSessionCreate(null(), &mut converter.session))?;
            for (key, value) in [
                (kVTPixelTransferPropertyKey_DestinationColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2),
                (kVTPixelTransferPropertyKey_DestinationTransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2),
                (kVTPixelTransferPropertyKey_DestinationYCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2),
            ] {
                check("VTSessionSetProperty", VTSessionSetProperty(converter.session, key, value))?;
            }
        }
        Ok(converter)
    }

    pub fn is_for(&self, width: u32, height: u32) -> bool {
        (self.width, self.height) == (width as usize, height as usize)
    }

    /// The frame as RGBA without padding, turned clockwise by `turns` quarters
    ///
    /// # Safety
    /// `frame` must be a valid `CVPixelBufferRef`.
    pub unsafe fn convert(&mut self, frame: *mut c_void, turns: u32) -> Result<Vec<u8>, String> {
        check("VTPixelTransferSessionTransferImage", VTPixelTransferSessionTransferImage(self.session, frame, self.buffer))?;

        let (width, height) = if turns % 2 == 1 { (self.height, self.width) } else { (self.width, self.height) };
        let mut rgba = vec![0u8; width * height * 4];
        let output = ImageBuffer { data: rgba.as_mut_ptr(), height, width, row_bytes: width * 4 };

        check("CVPixelBufferLockBaseAddress", CVPixelBufferLockBaseAddress(self.buffer, READ_ONLY))?;
        let converted = ImageBuffer {
            data: CVPixelBufferGetBaseAddress(self.buffer),
            height: self.height,
            width: self.width,
            row_bytes: CVPixelBufferGetBytesPerRow(self.buffer),
        };
        // vImage counts quarters the other way
        let turned = vImageRotate90_ARGB8888(&converted, &output, ((4 - turns % 4) % 4) as u8, [0u8; 4].as_ptr(), 0);
        CVPixelBufferUnlockBaseAddress(self.buffer, READ_ONLY);
        check("vImageRotate90_ARGB8888", turned as i32)?;
        // BGRA to RGBA, in place
        check("vImagePermuteChannels_ARGB8888", vImagePermuteChannels_ARGB8888(&output, &output, [2u8, 1, 0, 3].as_ptr(), 0) as i32)?;
        Ok(rgba)
    }
}

impl Drop for Converter {
    fn drop(&mut self) {
        // SAFETY: we own both, if they were made
        unsafe {
            if !self.session.is_null() {
                VTPixelTransferSessionInvalidate(self.session);
                CFRelease(self.session);
            }
            if !self.buffer.is_null() {
                CFRelease(self.buffer);
            }
        }
    }
}

fn check(what: &str, status: i32) -> Result<(), String> {
    if status == 0 { Ok(()) } else { Err(format!("{what} failed: {status}")) }
}
