//! Минимальные UEFI-структуры и Boot Services для handoff.
//!
//! Нужны только `GetMemoryMap` и `ExitBootServices`. Все смещения — x64
//! (указатель = 8 байт). ABI — EFIAPI = MSVC (`extern "C"` на таргете
//! `x86_64-unknown-uefi`).

pub const EFI_SUCCESS: usize = 0;
pub const EFI_INVALID_PARAMETER: usize = 2;
pub const EFI_BUFFER_TOO_SMALL: usize = 5;

/// Смещение поля BootServices внутри EFI_SYSTEM_TABLE (x64).
const ST_BOOT_SERVICES: usize = 96;
/// Смещение GetMemoryMap внутри EFI_BOOT_SERVICES (x64).
const BS_GET_MEMORY_MAP: usize = 56;
/// Смещение ExitBootServices внутри EFI_BOOT_SERVICES (x64).
const BS_EXIT_BOOT_SERVICES: usize = 232;

/// Буфер карты памяти, 64 КиБ. Тип `[u64; ...]` даёт выравнивание 8 байт —
/// обязательно: EFI_MEMORY_DESCRIPTOR содержит 64-битные поля (PhysicalStart,
/// NumberOfPages, Attribute), и прошивка пишет их 8-байтными доступами.
const MAP_BUF_BYTES: usize = 64 * 1024;
static mut MEMORY_MAP_BUF: [u64; MAP_BUF_BYTES / 8] = [0; MAP_BUF_BYTES / 8];

/// EFI_MEMORY_DESCRIPTOR (40 байт на x64).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MemoryDescriptor {
    pub typ: u32,
    pub _pad: u32,
    pub phys_start: u64,
    pub _virt_start: u64,
    pub num_pages: u64,
    pub attribute: u64,
}

impl MemoryDescriptor {
    pub const ZERO: MemoryDescriptor = MemoryDescriptor {
        typ: 0,
        _pad: 0,
        phys_start: 0,
        _virt_start: 0,
        num_pages: 0,
        attribute: 0,
    };
}

/// Снимок карты памяти для построения identity-map.
pub struct MemoryMap {
    pub key: usize,
    pub descriptor_size: usize,
    pub descriptor_count: usize,
    pub descriptor_ptr: *const MemoryDescriptor,
}

type GetMemoryMapFn = unsafe extern "efiapi" fn(
    memory_map_size: *mut usize,
    memory_map: *mut MemoryDescriptor,
    map_key: *mut usize,
    descriptor_size: *mut usize,
    descriptor_version: *mut u32,
) -> usize;

type ExitBootServicesFn = unsafe extern "efiapi" fn(image_handle: *mut u8, map_key: usize) -> usize;

/// Указатель на BootServices из таблицы системы.
pub unsafe fn boot_services(system_table: *mut u8) -> *const u8 {
    // SAFETY: system_table — валидный указатель прошивки; смещение +96 известно.
    unsafe { core::ptr::read_unaligned((system_table as usize + ST_BOOT_SERVICES) as *const usize) as *const u8 }
}

unsafe fn get_memory_map_fn(bs: *const u8) -> GetMemoryMapFn {
    // SAFETY: смещение +56 внутри таблицы Boot Services.
    unsafe { core::mem::transmute(core::ptr::read_unaligned((bs as usize + BS_GET_MEMORY_MAP) as *const usize)) }
}

unsafe fn exit_boot_services_fn(bs: *const u8) -> ExitBootServicesFn {
    // SAFETY: смещение +232 внутри таблицы Boot Services.
    unsafe { core::mem::transmute(core::ptr::read_unaligned((bs as usize + BS_EXIT_BOOT_SERVICES) as *const usize)) }
}

/// Получить карту памяти. Буфер статический (64 КиБ).
///
/// При нехватке буфера (не ждём) печатает диагностику и виснет — возвращать
/// карту с неверным размером нельзя.
pub unsafe fn get_memory_map(bs: *const u8) -> MemoryMap {
    let get_mm = unsafe { get_memory_map_fn(bs) };
    let mut map_size = MAP_BUF_BYTES;
    let mut map_key = 0usize;
    let mut desc_size = 0usize;
    let mut desc_version = 0u32;
    // SAFETY: буфер статический, живёт всю жизнь программы.
    let buf = core::ptr::addr_of_mut!(MEMORY_MAP_BUF) as *mut MemoryDescriptor;
    let status = unsafe { get_mm(&mut map_size, buf, &mut map_key, &mut desc_size, &mut desc_version) };

    if status != EFI_SUCCESS {
        crate::console::uart_write_str("GetMemoryMap status=");
        crate::console::uart_write_dec(status as u64);
        crate::console::uart_write_str(" needed=");
        crate::console::uart_write_dec(map_size as u64);
        crate::console::uart_write_str("\r\n");
        loop {
            core::hint::spin_loop();
        }
    }

    let descriptor_count = if desc_size == 0 { 0 } else { map_size / desc_size };

    MemoryMap {
        key: map_key,
        descriptor_size: desc_size,
        descriptor_count,
        descriptor_ptr: buf,
    }
}

/// Выйти из Boot Services. Возвращает EFI_STATUS (0 = успех, 2 = ключ сменился).
pub unsafe fn exit_boot_services(bs: *const u8, image_handle: *mut u8, map_key: usize) -> usize {
    let ebs = unsafe { exit_boot_services_fn(bs) };
    // SAFETY: сервисы ещё живы (вызываем до успешного выхода).
    unsafe { ebs(image_handle, map_key) }
}
