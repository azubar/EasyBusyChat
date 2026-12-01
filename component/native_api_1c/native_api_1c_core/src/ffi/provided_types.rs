use std::{
    ffi::{c_int, c_void},
    ptr,
    slice::from_raw_parts,
};

use chrono::{Datelike, Timelike};

use crate::interface::ParamValue;

use super::memory_manager::{AllocationError, MemoryManager};

/// Type representing 1C date and time values
/// # Fields
/// * `sec` - seconds after the minute - [0, 60] including leap second
/// * `min` - minutes after the hour - [0, 59]
/// * `hour` - hours since midnight - [0, 23]
/// * `mday` - day of the month - [1, 31]
/// * `mon` - month of the year - [0, 11]
/// * `year` - years since 1900
/// * `wday` - days since Sunday - [0, 6]
/// * `yday` - days since January 1 - [0, 365]
/// * `isdst` - daylight savings time flag
/// * `gmtoff` - seconds east of UTC (unix only)
/// * `zone` - timezone abbreviation (unix only)
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct Tm {
    pub sec: c_int,
    pub min: c_int,
    pub hour: c_int,
    pub mday: c_int,
    pub mon: c_int,
    pub year: c_int,
    pub wday: c_int,
    pub yday: c_int,
    pub isdst: c_int,

    #[cfg(target_family = "unix")]
    pub gmtoff: std::ffi::c_long,
    #[cfg(target_family = "unix")]
    pub zone: std::ffi::c_char,
}

impl From<&Tm> for chrono::NaiveDateTime {
    fn from(value: &Tm) -> Self {
        let default_time = chrono::NaiveDate::from_ymd_opt(1970, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();

        let from_result = chrono::NaiveDate::from_ymd_opt(
            1900 + value.year,
            (1 + value.mon) as u32,
            (value.mday) as u32,
        )
        .ok_or(());
        if from_result.is_err() {
            return default_time;
        }

        let from_result = from_result.unwrap().and_hms_opt(
            value.hour as u32,
            value.min as u32,
            value.sec as u32,
        );
        if from_result.is_none() {
            return default_time;
        }

        from_result.unwrap()
    }
}

impl From<Tm> for chrono::NaiveDateTime {
    fn from(value: Tm) -> Self {
        Self::from(&value)
    }
}

impl From<&chrono::NaiveDateTime> for Tm {
    fn from(value: &chrono::NaiveDateTime) -> Self {
        Self {
            sec: value.time().second() as c_int,
            min: value.time().minute() as c_int,
            hour: value.time().hour() as c_int,
            mday: value.date().day() as c_int,
            mon: value.date().month0() as c_int,
            year: value.date().year() as c_int - 1900,
            wday: value.date().weekday().num_days_from_sunday() as c_int,
            yday: value.ordinal0() as c_int,
            isdst: 0,
            #[cfg(target_family = "unix")]
            gmtoff: 0,
            #[cfg(target_family = "unix")]
            zone: 0,
        }
    }
}

impl From<chrono::NaiveDateTime> for Tm {
    fn from(value: chrono::NaiveDateTime) -> Self {
        Self::from(&value)
    }
}

#[cfg(target_family = "unix")]
impl PartialEq for Tm {
    fn eq(&self, other: &Self) -> bool {
        self.sec == other.sec
            && self.min == other.min
            && self.hour == other.hour
            && self.mday == other.mday
            && self.mon == other.mon
            && self.year == other.year
            && self.wday == other.wday
            && self.yday == other.yday
            && self.isdst == other.isdst
            && self.gmtoff == other.gmtoff
            && self.zone == other.zone
    }
}

#[cfg(target_family = "windows")]
impl PartialEq for Tm {
    fn eq(&self, other: &Self) -> bool {
        self.sec == other.sec
            && self.min == other.min
            && self.hour == other.hour
            && self.mday == other.mday
            && self.mon == other.mon
            && self.year == other.year
            && self.wday == other.wday
            && self.yday == other.yday
            && self.isdst == other.isdst
    }
}

impl<'a> From<&'a TVariant> for ParamValue {
    fn from(param: &'a TVariant) -> ParamValue {
        // The type tag comes from host memory: unknown tags are not valid
        // `VariantType` values and are treated as unsupported (Empty).
        let Some(vt) = param.variant_type() else {
            return Self::Empty;
        };
        unsafe {
            match vt {
                VariantType::Empty => Self::Empty,
                // Read the byte: a host value other than 0/1 is not a valid `bool`.
                VariantType::Bool => Self::Bool(
                    ptr::addr_of!(param.value).cast::<u8>().read() != 0,
                ),
                VariantType::Int32 => Self::I32(param.value.i32),
                VariantType::Double => Self::F64(param.value.f64),
                VariantType::Time => Self::Date(param.value.tm),
                VariantType::WStr => Self::String(
                    host_slice(
                        param.value.data_str.ptr,
                        param.value.data_str.len,
                    )
                    .into(),
                ),
                VariantType::Blob => Self::Blob(
                    host_slice(
                        param.value.data_blob.ptr,
                        param.value.data_blob.len,
                    )
                    .into(),
                ),
                _ => Self::Empty,
            }
        }
    }
}

/// Builds a slice from a host-provided pointer and length. The platform may
/// pass a null pointer for an empty string or blob, which `from_raw_parts`
/// does not allow, so null or zero length yields an empty slice.
/// # Safety
/// For a non-null `ptr`, it must be valid for reads of `len` elements.
unsafe fn host_slice<'a, T>(ptr: *const T, len: u32) -> &'a [T] {
    if ptr.is_null() || len == 0 {
        return &[];
    }
    from_raw_parts(ptr, len as usize)
}

#[repr(u16)]
#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VariantType {
    Empty = 0,
    Null,
    Int16,     //int16_t
    Int32,     //int32_t
    Float,     //float
    Double,    //double
    Date,      //DATE (double)
    Time,      //struct tm
    PStr,      //struct str    string
    Interface, //struct iface
    Error,     //int32_t errCode
    Bool,      //bool
    Variant,   //struct _tVariant *
    Int8,      //int8_t
    UInt8,     //uint8_t
    UInt16,    //uint16_t
    UInt32,    //uint32_t
    Int64,     //int64_t
    UInt64,    //uint64_t
    Int,       //int   Depends on architecture
    UInt,      //unsigned int  Depends on architecture
    HResult,   //long hRes
    WStr,      //struct wstr
    Blob,      //means in struct str binary data contain
    ClsID,     //UUID

    Undefined = 0xFFFF,
}

impl TryFrom<u16> for VariantType {
    type Error = u16;

    fn try_from(value: u16) -> Result<Self, u16> {
        Ok(match value {
            0 => Self::Empty,
            1 => Self::Null,
            2 => Self::Int16,
            3 => Self::Int32,
            4 => Self::Float,
            5 => Self::Double,
            6 => Self::Date,
            7 => Self::Time,
            8 => Self::PStr,
            9 => Self::Interface,
            10 => Self::Error,
            11 => Self::Bool,
            12 => Self::Variant,
            13 => Self::Int8,
            14 => Self::UInt8,
            15 => Self::UInt16,
            16 => Self::UInt32,
            17 => Self::Int64,
            18 => Self::UInt64,
            19 => Self::Int,
            20 => Self::UInt,
            21 => Self::HResult,
            22 => Self::WStr,
            23 => Self::Blob,
            24 => Self::ClsID,
            0xFFFF => Self::Undefined,
            other => return Err(other),
        })
    }
}

/// Type representing stored String data
/// # Fields
/// * `ptr` - pointer to the data
/// * `len` - length of the data
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DataStr {
    pub ptr: *mut u16,
    pub len: u32,
}

/// Type representing stored Blob data
/// # Fields
/// * `ptr` - pointer to the data
/// * `len` - length of the data
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DataBlob {
    pub ptr: *mut u8,
    pub len: u32,
}

/// Type encapsulating 1C variant values
/// # Fields
/// * `bool` - boolean value
/// * `i32` - integer value
/// * `f64` - float value
/// * `tm` - date-time value
/// * `data_str` - UTF-16 string value
/// * `data_blob` - blob value
#[repr(C)]
pub union VariantValue {
    pub bool: bool,
    pub i32: i32,
    pub f64: f64,
    pub tm: Tm,
    pub data_str: DataStr,
    pub data_blob: DataBlob,
}

/// Type encapsulating 1C variant values for internal use
#[repr(C)]
pub struct TVariant {
    pub value: VariantValue,
    pub elements: u32, //Dimension for an one-dimensional array in pvarVal
    /// Raw type tag as stored by the platform; see [`TVariant::variant_type`].
    /// Kept as `u16` because an unknown tag in a `#[repr(u16)]` enum is UB.
    pub vt: u16,
}

impl Default for TVariant {
    fn default() -> Self {
        Self {
            value: VariantValue {
                data_str: DataStr {
                    ptr: ptr::null_mut(),
                    len: 0,
                },
            },
            elements: 0,
            vt: VariantType::Empty as u16,
        }
    }
}

impl TVariant {
    /// Returns the type of the value, or `None` for a tag unknown to this crate.
    pub fn variant_type(&self) -> Option<VariantType> {
        VariantType::try_from(self.vt).ok()
    }

    fn set_type(&mut self, vt: VariantType) {
        self.vt = vt as u16;
    }

    /// # Safety
    /// This function is unsafe because it manipulates pointers, provided by the 1C platform.
    /// Function is safe as long as 1C platform provides valid pointers.
    pub unsafe fn update_to_str(
        &mut self,
        mem_mngr: &MemoryManager,
        v: &[u16],
    ) -> Result<u32, AllocationError> {
        let old_pointer = self.owned_pointer();

        let ptr = mem_mngr.alloc_str(v.len())?;
        ptr::copy_nonoverlapping(v.as_ptr(), ptr.as_ptr(), v.len());

        *ptr.as_ptr().add(v.len()) = 0;
        self.value.data_str.ptr = ptr.as_ptr();
        self.value.data_str.len = v.len() as u32;

        if !old_pointer.is_null() {
            mem_mngr.free_memory(&mut old_pointer.cast::<c_void>());
        }

        self.set_type(VariantType::WStr);

        Ok(self.value.data_str.len)
    }

    /// # Safety
    /// This function is unsafe because it manipulates pointers, provided by the 1C platform.
    /// Function is safe as long as 1C platform provides valid pointers.
    pub unsafe fn update_to_blob(
        &mut self,
        mem_mngr: &MemoryManager,
        v: &[u8],
    ) -> Result<u32, AllocationError> {
        let old_pointer = self.owned_pointer();

        let ptr = mem_mngr.alloc_blob(v.len())?;
        ptr::copy_nonoverlapping(v.as_ptr(), ptr.as_ptr(), v.len());

        self.value.data_blob.ptr = ptr.as_ptr();
        self.value.data_blob.len = v.len() as u32;

        if !old_pointer.is_null() {
            mem_mngr.free_memory(&mut old_pointer.cast::<c_void>());
        }

        self.set_type(VariantType::Blob);

        Ok(self.value.data_blob.len)
    }

    pub fn update_to_bool(&mut self, v: bool) {
        self.value.bool = v;
        self.set_type(VariantType::Bool);
    }

    pub fn update_to_i32(&mut self, v: i32) {
        self.value.i32 = v;
        self.set_type(VariantType::Int32);
    }

    pub fn update_to_f64(&mut self, v: f64) {
        self.value.f64 = v;
        self.set_type(VariantType::Double);
    }

    pub fn update_to_date(&mut self, v: Tm) {
        self.value.tm = v;
        self.set_type(VariantType::Time);
    }

    /// Releases memory owned by the value (string or blob) and resets it
    /// to `Empty`.
    pub fn clear(&mut self, mem_mngr: &MemoryManager) {
        let mut old = self.owned_pointer();
        if !old.is_null() {
            mem_mngr.free_memory(&mut old);
        }
        *self = Self::default();
    }

    fn owned_pointer(&self) -> *mut c_void {
        match self.variant_type() {
            Some(VariantType::WStr) => unsafe {
                self.value.data_str.ptr.cast()
            },
            Some(VariantType::Blob) => unsafe {
                self.value.data_blob.ptr.cast()
            },
            _ => ptr::null_mut(),
        }
    }

    pub fn update_from_return(
        &mut self,
        mem_mngr: &MemoryManager,
        value: &ParamValue,
    ) -> Result<(), AllocationError> {
        match value {
            ParamValue::String(v) => unsafe {
                self.update_to_str(mem_mngr, v.as_slice())?;
            },
            ParamValue::Blob(v) => unsafe {
                self.update_to_blob(mem_mngr, v.as_slice())?;
            },
            scalar => {
                self.clear(mem_mngr);
                match scalar {
                    ParamValue::Empty => {}
                    ParamValue::Bool(v) => self.update_to_bool(*v),
                    ParamValue::I32(v) => self.update_to_i32(*v),
                    ParamValue::F64(v) => self.update_to_f64(*v),
                    ParamValue::Date(v) => self.update_to_date(*v),
                    _ => unreachable!(),
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod allocation_regressions {
    use super::super::memory_manager::audit_allocator as allocator;
    use super::*;
    #[test]
    fn numeric_to_string_never_frees_scalar_as_pointer_and_string_is_terminated(
    ) {
        allocator::FREED.with(|f| f.borrow_mut().clear());
        let mem = allocator::manager(false);
        let mut v = TVariant::default();
        v.update_to_i32(42);
        v.update_from_return(&mem, &ParamValue::String(vec![65]))
            .unwrap_or_else(|_| panic!("allocation failed"));
        assert!(!allocator::FREED.with(|f| f.borrow().contains(&42)));
        unsafe {
            assert_eq!(*v.value.data_str.ptr.add(1), 0);
        }
        v.update_from_return(&mem, &ParamValue::Bool(true))
            .unwrap_or_else(|_| panic!("conversion failed"));
        assert_eq!(allocator::FREED.with(|f| f.borrow().len()), 1);
    }
    #[test]
    fn returned_string_length_excludes_terminator() {
        let mem = allocator::manager(false);
        let mut v = TVariant::default();
        v.update_from_return(
            &mem,
            &ParamValue::String(vec![112, 111, 110, 103]),
        )
        .unwrap_or_else(|_| panic!("allocation failed"));
        unsafe {
            assert_eq!(v.value.data_str.len, 4);
            assert_eq!(*v.value.data_str.ptr.add(4), 0);
        }
        v.clear(&mem);
    }
    #[test]
    fn clear_frees_owned_value_and_resets_to_empty() {
        allocator::FREED.with(|f| f.borrow_mut().clear());
        let mem = allocator::manager(false);
        let mut v = TVariant::default();
        v.update_from_return(&mem, &ParamValue::Blob(vec![1, 2, 3]))
            .unwrap_or_else(|_| panic!("allocation failed"));
        let ptr = unsafe { v.value.data_blob.ptr as usize };
        v.clear(&mem);
        assert!(allocator::FREED.with(|f| f.borrow().contains(&ptr)));
        assert_eq!(v.variant_type(), Some(VariantType::Empty));
        v.clear(&mem); // clearing an empty value frees nothing
        assert_eq!(allocator::FREED.with(|f| f.borrow().len()), 1);
    }
    #[test]
    fn allocation_failure_is_returned_and_does_not_destroy_previous_value() {
        let mut v = TVariant::default();
        v.update_to_i32(42);
        assert!(v
            .update_from_return(
                &allocator::manager(true),
                &ParamValue::String(vec![65])
            )
            .is_err());
        assert_eq!(v.variant_type(), Some(VariantType::Int32));
        unsafe {
            assert_eq!(v.value.i32, 42);
        }
    }
}

#[cfg(test)]
mod host_value_regressions {
    use super::*;

    fn variant(vt: u16) -> TVariant {
        TVariant {
            vt,
            ..TVariant::default()
        }
    }

    #[test]
    fn null_or_empty_host_strings_and_blobs_are_empty_values() {
        let mut v = variant(VariantType::WStr as u16);
        assert_eq!(ParamValue::from(&v), ParamValue::String(vec![]));
        v.value.data_str.len = 5; // null pointer with a bogus length
        assert_eq!(ParamValue::from(&v), ParamValue::String(vec![]));

        let mut data = [65u16, 66];
        v.value.data_str = DataStr {
            ptr: data.as_mut_ptr(),
            len: 0,
        };
        assert_eq!(ParamValue::from(&v), ParamValue::String(vec![]));
        v.value.data_str.len = 2;
        assert_eq!(ParamValue::from(&v), ParamValue::String(vec![65, 66]));

        let mut v = variant(VariantType::Blob as u16);
        v.value.data_blob.len = 3;
        assert_eq!(ParamValue::from(&v), ParamValue::Blob(vec![]));
    }

    #[test]
    fn unknown_type_tags_are_unsupported_not_undefined_behaviour() {
        for tag in [25u16, 100, 0x7FFF, 0xFFFE] {
            let v = variant(tag);
            assert_eq!(v.variant_type(), None);
            assert_eq!(ParamValue::from(&v), ParamValue::Empty);
            assert!(v.owned_pointer().is_null());
        }
        assert_eq!(VariantType::try_from(22), Ok(VariantType::WStr));
        assert_eq!(VariantType::try_from(0xFFFF), Ok(VariantType::Undefined));
        for tag in 0u16..=24 {
            assert_eq!(VariantType::try_from(tag).map(|t| t as u16), Ok(tag));
        }
    }

    #[test]
    fn host_bool_is_read_as_byte() {
        let mut v = variant(VariantType::Bool as u16);
        unsafe {
            ptr::addr_of_mut!(v.value).cast::<u8>().write(2);
        }
        assert_eq!(ParamValue::from(&v), ParamValue::Bool(true));
    }
}
