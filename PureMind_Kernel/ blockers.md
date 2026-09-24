# 🚩 Technical Blockers & Challenges (Framebuffer Phase)

This document records the specific technical obstacles encountered during the attempt to implement a direct Framebuffer in the Pure Mind OS kernel.

## ❌ The "UEFI-RS" Dependency Trap
The primary blocker is a mismatch between the current version of the `uefi` crate (0.24.0) and the assumed API.

### 1. API Inconsistency
- **`locate_protocol_by_guid`**: This method is missing from `&BootServices` in the current environment.
- **`OpenProtocolParams`**: Does not implement `Default`. Fields `controller` and `handle` are `Option<Handle>`, which caused type mismatches during manual initialization.
- **`OpenProtocolAttributes`**: Missing `default()` and `None` variants, making it difficult to open protocols with standard parameters.
- **Import Errors**: `uefi::proto::gop` was not found, indicating that GOP protocols might be behind a feature flag that is either missing or renamed in version 0.24.0.

### 2. Type System Conflicts
- **`Status` Formatting**: `uefi::Status` does not implement `LowerHex`, preventing the use of `{:x}` for debugging UEFI return codes.
- **Pointer Arithmetic**: Conflict between `u32` (from GOP resolution) and `usize` (required for pointer `.add()`), requiring explicit casting.

## 🛠 Attempted Solutions
- **High-level API**: Tried using `locate_protocol` and `open_protocol`. $\rightarrow$ **Failed** due to missing methods/types.
- **Custom Image Creation**: Attempted to build a FAT12 image via Python. $\rightarrow$ **Failed** due to complex FAT specifications (replaced by QEMU's `fat:rw` folder mapping).
- **Raw GUID Search**: Attempted to find GOP by GUID. $\rightarrow$ **Failed** due to `locate_protocol_by_guid` missing in the crate.

## 🎯 The "Silver Bullet" Path for the Next Agent
To successfully implement the Framebuffer, the next agent should **avoid the high-level `uefi-rs` protocol wrappers** and instead:
1. Use `system_table.boot_services()` to get the raw pointer to the Boot Services table.
2. Call the `LocateProtocol` function directly via an `extern "C"` function pointer at the correct offset in the UEFI table.
3. Manually cast the resulting handle to a `GopInterface` structure (defined as `#[repr(C)]`).
4. Directly invoke the `QueryMode` function pointer to get the `FrameBuffer` address.
