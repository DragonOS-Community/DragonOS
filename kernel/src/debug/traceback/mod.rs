#![allow(function_casts_as_integer)]

use core::ffi::CStr;

#[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
#[linkage = "weak"]
#[no_mangle]
fn kallsyms_address() {}
#[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
#[linkage = "weak"]
#[no_mangle]
fn kallsyms_num() {}
#[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
#[linkage = "weak"]
#[no_mangle]
fn kallsyms_names_index() {}
#[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
#[linkage = "weak"]
#[no_mangle]
fn kallsyms_names() {}

#[cfg(all(target_arch = "x86_64", feature = "pvm"))]
extern "C" {
    static kallsyms_address: u64;
    static kallsyms_num: usize;
    static kallsyms_names_index: u64;
    static kallsyms_names: u8;
    static pvm_kallsyms_text_base: u8;
}

unsafe fn symbol_tables() -> (&'static [u64], &'static [u64], *const u8) {
    #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
    let (addresses, names_index, names, count) = (
        &raw const kallsyms_address,
        &raw const kallsyms_names_index,
        &raw const kallsyms_names,
        kallsyms_num,
    );
    #[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
    let (addresses, names_index, names, count) = (
        kallsyms_address as *const u64,
        kallsyms_names_index as *const u64,
        kallsyms_names as *const u8,
        kallsyms_num as usize,
    );
    (
        core::slice::from_raw_parts(addresses, count),
        core::slice::from_raw_parts(names_index, count),
        names,
    )
}

fn runtime_address(address: u64) -> u64 {
    #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
    {
        address + (&raw const pvm_kallsyms_text_base) as u64
    }
    #[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
    address
}

/// print the func name according to the pc address and
/// return true if the func is kernel_main
pub unsafe fn lookup_kallsyms(addr: u64, level: i32) -> bool {
    let (kallsyms_address_list, sym_names_index, sym_names) = symbol_tables();
    let sym_num = kallsyms_address_list.len();
    #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
    if sym_num == 0 {
        println!("[{}] function:unknown address:{:#018x}", level, addr);
        return false;
    }
    let mut index = usize::MAX;
    for i in 0..sym_num - 1 {
        if addr > runtime_address(kallsyms_address_list[i])
            && addr <= runtime_address(kallsyms_address_list[i + 1])
        {
            index = i;
            break;
        }
    }
    let mut is_kernel_main = false;
    if index < sym_num {
        let sym_name = CStr::from_ptr(sym_names.add(sym_names_index[index] as usize) as _)
            .to_str()
            .unwrap();
        if sym_name.starts_with("kernel_main") {
            is_kernel_main = true;
        }
        println!(
            "[{}] function:{}() \t(+) {:04} address:{:#018x}",
            level,
            sym_name,
            addr - runtime_address(kallsyms_address_list[index]),
            addr
        );
    } else {
        let last_address = runtime_address(kallsyms_address_list[sym_num - 1]);
        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        let offset = addr.saturating_sub(last_address);
        #[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
        let offset = addr - last_address;
        println!(
            "[{}] function:unknown \t(+) {:04} address:{:#018x}",
            level, offset, addr
        );
    };
    return is_kernel_main;
}

/// Get the address of the symbol
pub unsafe fn addr_from_symbol(symbol: &str) -> Option<u64> {
    let (kallsyms_address_list, sym_names_index_list, sym_names) = symbol_tables();
    for i in 0..kallsyms_address_list.len() {
        let sym_name_cstr = CStr::from_ptr(sym_names.add(sym_names_index_list[i] as usize) as _);
        let sym_name = sym_name_cstr.to_str().unwrap();
        if sym_name == symbol {
            return Some(runtime_address(kallsyms_address_list[i]));
        }
    }
    None
}
