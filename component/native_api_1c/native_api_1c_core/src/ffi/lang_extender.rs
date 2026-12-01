use super::{
    get_str, guard_unwind, memory_manager::MemoryManager, offset,
    provided_types::TVariant,
};
use crate::interface::{AddInWrapper, ParamValue, ParamValues};
use std::{
    ffi::c_long,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr::{self},
    slice::from_raw_parts_mut,
};

// Null is valid for the no-argument Native API call; negative counts are never valid slices.
unsafe fn parameter_slice<'a>(
    params: *mut TVariant,
    count: c_long,
) -> Option<&'a mut [TVariant]> {
    if count < 0 {
        return None;
    }
    if count == 0 {
        return Some(&mut []);
    }
    if params.is_null() || !params.is_aligned() {
        return None;
    }
    let length = count as usize;
    if length > isize::MAX as usize / std::mem::size_of::<TVariant>() {
        return None;
    }
    Some(from_raw_parts_mut(params, length))
}

type This<T> = super::This<{ offset::LANG_EXTENDER }, T>;

#[repr(C)]
pub struct LanguageExtenderBaseVTable<T: AddInWrapper> {
    dtor: usize,
    #[cfg(target_family = "unix")]
    dtor2: usize,
    register_extension_as:
        unsafe extern "system" fn(&mut This<T>, *mut *mut u16) -> bool,
    get_n_props: unsafe extern "system" fn(&mut This<T>) -> c_long,
    find_prop: unsafe extern "system" fn(&mut This<T>, *const u16) -> c_long,
    get_prop_name:
        unsafe extern "system" fn(&mut This<T>, c_long, c_long) -> *const u16,
    get_prop_val:
        unsafe extern "system" fn(&mut This<T>, c_long, *mut TVariant) -> bool,
    set_prop_val: unsafe extern "system" fn(
        &mut This<T>,
        c_long,
        *const TVariant,
    ) -> bool,
    is_prop_readable: unsafe extern "system" fn(&mut This<T>, c_long) -> bool,
    is_prop_writable: unsafe extern "system" fn(&mut This<T>, c_long) -> bool,
    get_n_methods: unsafe extern "system" fn(&mut This<T>) -> c_long,
    find_method: unsafe extern "system" fn(&mut This<T>, *const u16) -> c_long,
    get_method_name:
        unsafe extern "system" fn(&mut This<T>, c_long, c_long) -> *const u16,
    get_n_params: unsafe extern "system" fn(&mut This<T>, c_long) -> c_long,
    get_param_def_value: unsafe extern "system" fn(
        &mut This<T>,
        c_long,
        c_long,
        *mut TVariant,
    ) -> bool,
    has_ret_val: unsafe extern "system" fn(&mut This<T>, c_long) -> bool,
    call_as_proc: unsafe extern "system" fn(
        &mut This<T>,
        c_long,
        *mut TVariant,
        c_long,
    ) -> bool,
    call_as_func: unsafe extern "system" fn(
        &mut This<T>,
        c_long,
        *mut TVariant,
        *mut TVariant,
        c_long,
    ) -> bool,
}

/// Like `guard_unwind`, for entry points whose error value is `-1`.
fn guard_not_found(callback: impl FnOnce() -> c_long) -> c_long {
    catch_unwind(AssertUnwindSafe(callback)).unwrap_or(-1)
}

/// Like `guard_unwind`, for entry points whose error value is a null pointer.
fn guard_null(callback: impl FnOnce() -> *const u16) -> *const u16 {
    catch_unwind(AssertUnwindSafe(callback)).unwrap_or(ptr::null())
}

unsafe extern "system" fn register_extension_as<T: AddInWrapper>(
    this: &mut This<T>,
    name: *mut *mut u16,
) -> bool {
    guard_unwind(|| unsafe {
        if name.is_null() {
            return false;
        }
        let component = this.get_component();
        let Some(allocator) = component.memory_manager_ptr else {
            return false;
        };

        let extension_name = component.addin.register_extension_as();

        let Ok(ptr) = allocator.alloc_str(extension_name.len()) else {
            return false;
        };
        ptr::copy_nonoverlapping(
            extension_name.as_ptr(),
            ptr.as_ptr(),
            extension_name.len(),
        );
        *name = ptr.as_ptr();

        true
    })
}

unsafe extern "system" fn get_n_props<T: AddInWrapper>(
    this: &mut This<T>,
) -> c_long {
    guard_unwind(|| unsafe {
        let component = this.get_component();
        component.addin.get_n_props() as c_long
    })
}

unsafe extern "system" fn find_prop<T: AddInWrapper>(
    this: &mut This<T>,
    name: *const u16,
) -> c_long {
    guard_not_found(|| unsafe {
        if name.is_null() {
            return -1;
        }
        let component = this.get_component();
        let name = get_str(name);
        match component.addin.find_prop(name) {
            Some(i) => i as c_long,
            None => -1,
        }
    })
}

unsafe extern "system" fn get_prop_name<T: AddInWrapper>(
    this: &mut This<T>,
    num: c_long,
    alias: c_long,
) -> *const u16 {
    guard_null(|| unsafe {
        let component = this.get_component();
        let Some(allocator) = component.memory_manager_ptr else {
            return ptr::null();
        };
        let Some(prop_name) =
            component.addin.get_prop_name(num as usize, alias as usize)
        else {
            return ptr::null();
        };
        let Ok(ptr) = allocator.alloc_str(prop_name.len()) else {
            return ptr::null();
        };
        ptr::copy_nonoverlapping(
            prop_name.as_ptr(),
            ptr.as_ptr(),
            prop_name.len(),
        );

        ptr.as_ptr()
    })
}

unsafe extern "system" fn get_prop_val<T: AddInWrapper>(
    this: &mut This<T>,
    num: c_long,
    val: *mut TVariant,
) -> bool {
    guard_unwind(|| unsafe {
        let Some(val) = val.as_mut() else {
            return false;
        };
        let component = this.get_component();
        let Some(mem_mngr) = component.memory_manager_ptr else {
            return false;
        };

        let prop_val_result = component.addin.get_prop_val(num as usize);
        match prop_val_result {
            Ok(prop_val) => val.update_from_return(mem_mngr, &prop_val).is_ok(),
            Err(_) => false,
        }
    })
}

unsafe extern "system" fn set_prop_val<T: AddInWrapper>(
    this: &mut This<T>,
    num: c_long,
    val: *const TVariant,
) -> bool {
    guard_unwind(|| unsafe {
        let Some(val) = val.as_ref() else {
            return false;
        };
        this.get_component()
            .addin
            .set_prop_val(num as usize, val.into())
            .is_ok()
    })
}

unsafe extern "system" fn is_prop_readable<T: AddInWrapper>(
    this: &mut This<T>,
    num: c_long,
) -> bool {
    guard_unwind(|| unsafe {
        this.get_component().addin.is_prop_readable(num as usize)
    })
}

unsafe extern "system" fn is_prop_writable<T: AddInWrapper>(
    this: &mut This<T>,
    num: c_long,
) -> bool {
    guard_unwind(|| unsafe {
        let component = this.get_component();
        component.addin.is_prop_writable(num as usize)
    })
}

unsafe extern "system" fn get_n_methods<T: AddInWrapper>(
    this: &mut This<T>,
) -> c_long {
    guard_unwind(|| unsafe {
        let component = this.get_component();
        component.addin.get_n_methods() as c_long
    })
}

unsafe extern "system" fn find_method<T: AddInWrapper>(
    this: &mut This<T>,
    name: *const u16,
) -> c_long {
    guard_not_found(|| unsafe {
        if name.is_null() {
            return -1;
        }
        let component = this.get_component();
        let name = get_str(name);
        match component.addin.find_method(name) {
            Some(i) => i as c_long,
            None => -1,
        }
    })
}

unsafe extern "system" fn get_method_name<T: AddInWrapper>(
    this: &mut This<T>,
    num: c_long,
    alias: c_long,
) -> *const u16 {
    guard_null(|| unsafe {
        let component = this.get_component();
        let Some(allocator) = component.memory_manager_ptr else {
            return ptr::null();
        };
        let Some(method_name) = component
            .addin
            .get_method_name(num as usize, alias as usize)
        else {
            return ptr::null();
        };
        let Ok(ptr) = allocator.alloc_str(method_name.len()) else {
            return ptr::null();
        };

        ptr::copy_nonoverlapping(
            method_name.as_ptr(),
            ptr.as_ptr(),
            method_name.len(),
        );

        ptr.as_ptr()
    })
}

unsafe extern "system" fn get_n_params<T: AddInWrapper>(
    this: &mut This<T>,
    num: c_long,
) -> c_long {
    guard_unwind(|| unsafe {
        let component = this.get_component();
        component.addin.get_n_params(num as usize) as c_long
    })
}

unsafe extern "system" fn get_param_def_value<T: AddInWrapper>(
    this: &mut This<T>,
    method_num: c_long,
    param_num: c_long,
    val: *mut TVariant,
) -> bool {
    guard_unwind(|| unsafe {
        let Some(val) = val.as_mut() else {
            return false;
        };
        let component = this.get_component();
        let Some(mem) = component.memory_manager_ptr else {
            return false;
        };

        let def_value_result = component
            .addin
            .get_param_def_value(method_num as usize, param_num as usize);
        match def_value_result {
            Some(def_value) => val.update_from_return(mem, &def_value).is_ok(),
            None => false,
        }
    })
}

unsafe extern "system" fn has_ret_val<T: AddInWrapper>(
    this: &mut This<T>,
    method_num: c_long,
) -> bool {
    guard_unwind(|| unsafe {
        let component = this.get_component();
        component.addin.has_ret_val(method_num as usize)
    })
}

/// Writes (possibly changed) parameter values back to the platform variants.
fn write_back_params(
    mem_mngr: &MemoryManager,
    parameters_raw: &mut [TVariant],
    parameters_values: &ParamValues,
) -> bool {
    parameters_raw
        .iter_mut()
        .zip(parameters_values.iter())
        .all(|(raw, value)| raw.update_from_return(mem_mngr, value).is_ok())
}

unsafe extern "system" fn call_as_proc<T: AddInWrapper>(
    this: &mut This<T>,
    method_num: c_long,
    params: *mut TVariant,
    size_array: c_long,
) -> bool {
    guard_unwind(|| unsafe {
        let component = this.get_component();
        let Some(mem_mngr) = component.memory_manager_ptr else {
            return false;
        };

        let Some(parameters_raw) = parameter_slice(params, size_array) else {
            return false;
        };
        let mut parameters_values = ParamValues::new(
            parameters_raw.iter().map(ParamValue::from).collect(),
        );

        let call_result = component
            .addin
            .call_as_proc(method_num as usize, &mut parameters_values);

        if call_result.is_err() {
            return false;
        }

        write_back_params(mem_mngr, parameters_raw, &parameters_values)
    })
}

unsafe extern "system" fn call_as_func<T: AddInWrapper>(
    this: &mut This<T>,
    method_num: c_long,
    ret_value: *mut TVariant,
    params: *mut TVariant,
    size_array: c_long,
) -> bool {
    guard_unwind(|| unsafe {
        let Some(ret_value) = ret_value.as_mut() else {
            return false;
        };
        let component = this.get_component();
        let Some(mem_mngr) = component.memory_manager_ptr else {
            return false;
        };

        let Some(parameters_raw) = parameter_slice(params, size_array) else {
            return false;
        };
        let mut parameters_values = ParamValues::new(
            parameters_raw.iter().map(ParamValue::from).collect(),
        );

        let call_result = component
            .addin
            .call_as_func(method_num as usize, &mut parameters_values);

        let Ok(ret_val) = call_result else {
            return false;
        };

        if ret_value.update_from_return(mem_mngr, &ret_val).is_err() {
            return false;
        }

        if !write_back_params(mem_mngr, parameters_raw, &parameters_values) {
            // The platform ignores the result of a failed call, so a string or
            // blob allocated for it would leak: release it and leave Empty.
            ret_value.clear(mem_mngr);
            return false;
        }

        true
    })
}

impl<T: AddInWrapper> Default for LanguageExtenderBaseVTable<T> {
    fn default() -> Self {
        Self {
            dtor: 0,
            #[cfg(target_family = "unix")]
            dtor2: 0,
            register_extension_as,
            get_n_props,
            find_prop,
            get_prop_name,
            get_prop_val,
            set_prop_val,
            is_prop_readable,
            is_prop_writable,
            get_n_methods,
            find_method,
            get_method_name,
            get_n_params,
            get_param_def_value,
            has_ret_val,
            call_as_proc,
            call_as_func,
        }
    }
}

#[cfg(test)]
mod parameter_regressions {
    use super::*;
    #[test]
    fn null_zero_argument_calls_are_valid_but_null_nonempty_and_negative_counts_are_rejected(
    ) {
        unsafe {
            assert_eq!(parameter_slice(ptr::null_mut(), 0).unwrap().len(), 0);
            assert!(parameter_slice(ptr::null_mut(), 1).is_none());
            assert!(parameter_slice(ptr::null_mut(), -1).is_none());
        }
    }

    #[test]
    fn panicking_entry_points_return_their_error_values() {
        assert_eq!(guard_not_found(|| panic!("must not cross FFI")), -1);
        assert!(guard_null(|| panic!("must not cross FFI")).is_null());
    }
}
