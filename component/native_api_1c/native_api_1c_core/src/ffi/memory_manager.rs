use std::{
    ffi::{c_ulong, c_void},
    ptr::{self, NonNull},
};

/// VTable for MemoryManager object, derived from Native API interface. See original
/// C++ implementation in [example project](https://its.1c.ru/db/files/1CITS/EXE/VNCOMPS/VNCOMPS.zip)
/// from 1C documentation
#[repr(C)]
struct MemoryManagerVTable {
    dtor: usize,
    #[cfg(target_family = "unix")]
    dtor2: usize,
    alloc_memory: unsafe extern "system" fn(
        &MemoryManager,
        *mut *mut c_void,
        c_ulong,
    ) -> bool,
    free_memory: unsafe extern "system" fn(&MemoryManager, *mut *mut c_void),
}

/// MemoryManager object, used to allocate memory for the AddIn
#[repr(C)]
pub struct MemoryManager {
    vptr: &'static MemoryManagerVTable,
}

pub struct AllocationError;

impl MemoryManager {
    /// Safe wrapper around `alloc_memory` method of the MemoryManager object
    /// to allocate memory for byte array
    /// # Arguments
    /// * `size` - size of the memory block to allocate
    /// # Returns
    /// `Result<NonNull<u8>, AllocationError>` - pointer to the allocated memory block
    pub fn alloc_blob(
        &self,
        size: usize,
    ) -> Result<NonNull<u8>, AllocationError> {
        let bytes: c_ulong =
            size.max(1).try_into().map_err(|_| AllocationError)?;
        let mut ptr = ptr::null_mut::<c_void>();
        unsafe {
            if (self.vptr.alloc_memory)(self, &mut ptr, bytes) {
                match NonNull::new(ptr as *mut u8) {
                    Some(ptr) => Ok(ptr),
                    None => Err(AllocationError),
                }
            } else {
                Err(AllocationError)
            }
        }
    }

    /// Safe wrapper around `alloc_memory` method of the MemoryManager object
    /// to allocate memory for UTF-16 string
    /// # Arguments
    /// * `size` - size of the memory block to allocate
    /// # Returns
    /// `Result<NonNull<u16>, AllocationError>` - pointer to the allocated memory block
    pub fn alloc_str(
        &self,
        size: usize,
    ) -> Result<NonNull<u16>, AllocationError> {
        let bytes: c_ulong = size
            .checked_add(1)
            .and_then(|s| s.checked_mul(2))
            .ok_or(AllocationError)?
            .try_into()
            .map_err(|_| AllocationError)?;
        let mut ptr = ptr::null_mut::<c_void>();
        unsafe {
            if (self.vptr.alloc_memory)(self, &mut ptr, bytes) {
                match NonNull::new(ptr as *mut u16) {
                    Some(ptr) => Ok(ptr),
                    None => Err(AllocationError),
                }
            } else {
                Err(AllocationError)
            }
        }
    }

    pub fn free_memory(&self, ptr: &mut *mut c_void) {
        unsafe {
            (self.vptr.free_memory)(self, ptr);
        }
    }
}

#[cfg(test)]
pub(crate) mod audit_allocator {
    use super::*;
    use std::cell::RefCell;
    thread_local! {pub static FREED:RefCell<Vec<usize>>=const { RefCell::new(vec![]) };static ALLOCATIONS:RefCell<Vec<(usize,std::alloc::Layout)>>=const { RefCell::new(vec![]) };}
    unsafe extern "system" fn allocate(
        _: &MemoryManager,
        out: *mut *mut c_void,
        size: c_ulong,
    ) -> bool {
        let layout =
            std::alloc::Layout::from_size_align(size as usize, 8).unwrap();
        let p = std::alloc::alloc_zeroed(layout);
        *out = p.cast();
        ALLOCATIONS.with(|a| a.borrow_mut().push((p as usize, layout)));
        !p.is_null()
    }
    unsafe extern "system" fn fail(
        _: &MemoryManager,
        _: *mut *mut c_void,
        _: c_ulong,
    ) -> bool {
        false
    }
    unsafe extern "system" fn free(_: &MemoryManager, ptr: *mut *mut c_void) {
        FREED.with(|f| f.borrow_mut().push(*ptr as usize));
        ALLOCATIONS.with(|a| {
            let mut a = a.borrow_mut();
            if let Some(i) = a.iter().position(|(p, _)| *p == *ptr as usize) {
                let (p, layout) = a.remove(i);
                std::alloc::dealloc(p as *mut u8, layout);
            }
        });
    }
    static OK: MemoryManagerVTable = MemoryManagerVTable {
        dtor: 0,
        #[cfg(target_family = "unix")]
        dtor2: 0,
        alloc_memory: allocate,
        free_memory: free,
    };
    static FAIL: MemoryManagerVTable = MemoryManagerVTable {
        dtor: 0,
        #[cfg(target_family = "unix")]
        dtor2: 0,
        alloc_memory: fail,
        free_memory: free,
    };
    pub fn manager(failing: bool) -> MemoryManager {
        MemoryManager {
            vptr: if failing { &FAIL } else { &OK },
        }
    }
}
