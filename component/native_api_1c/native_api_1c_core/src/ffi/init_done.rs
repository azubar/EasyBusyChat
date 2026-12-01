use std::ffi::c_long;

use super::{
    connection::Connection, guard_unwind, memory_manager::MemoryManager, offset,
};
use crate::interface::AddInWrapper;

type This<T> = super::This<{ offset::INIT_DONE }, T>;

#[repr(C)]
pub struct InitDoneBaseVTable<T: AddInWrapper> {
    dtor: usize,
    #[cfg(target_family = "unix")]
    dtor2: usize,
    init: unsafe extern "system" fn(&mut This<T>, *const Connection) -> bool,
    set_mem_manager:
        unsafe extern "system" fn(&mut This<T>, *const MemoryManager) -> bool,
    get_info: unsafe extern "system" fn(&mut This<T>) -> c_long,
    done: unsafe extern "system" fn(&mut This<T>),
}

unsafe extern "system" fn init<T: AddInWrapper>(
    this: &mut This<T>,
    interface: *const Connection,
) -> bool {
    guard_unwind(|| unsafe {
        // The platform keeps the connection alive until Done.
        let Some(interface) = interface.as_ref() else {
            return false;
        };
        let component = this.get_component();
        component.addin.init(interface)
    })
}

unsafe extern "system" fn set_mem_manager<T: AddInWrapper>(
    this: &mut This<T>,
    mem: *const MemoryManager,
) -> bool {
    guard_unwind(|| unsafe {
        // The platform keeps the memory manager alive until Done.
        let Some(mem) = mem.as_ref() else {
            return false;
        };
        let component = this.get_component();
        component.memory_manager_ptr = Some(mem);
        true
    })
}

unsafe extern "system" fn get_info<T: AddInWrapper>(
    this: &mut This<T>,
) -> c_long {
    guard_unwind(|| unsafe {
        let component = this.get_component();
        component.addin.get_info() as c_long
    })
}

unsafe extern "system" fn done<T: AddInWrapper>(this: &mut This<T>) {
    guard_unwind(|| unsafe {
        let component = this.get_component();
        component.addin.done()
    });
}

impl<T: AddInWrapper> Default for InitDoneBaseVTable<T> {
    fn default() -> Self {
        Self {
            dtor: 0,
            #[cfg(target_family = "unix")]
            dtor2: 0,
            init,
            set_mem_manager,
            get_info,
            done,
        }
    }
}
