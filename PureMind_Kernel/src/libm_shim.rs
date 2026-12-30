//! Два символа, которых требует компоновщик на bare-metal целях.
//!
//! Свежие `compiler_builtins` содержат реализацию `f128` и ссылаются на
//! `fmal`/`rintl` из libm. На цели `x86_64-unknown-uefi` libm нет
//! (`/NODEFAULTLIB`), поэтому сборка падает с `undefined symbol: fmal`
//! (проверено на nightly 1.101 и 1.103). Ядро не использует `f128` — эти
//! функции существуют только для компоновщика. На цели MSVC `long double` —
//! это `f64`, поэтому реализации честные для этого типа, а не заглушки.
//! Методы округления `f64` в `no_std` недоступны (сами тянут libm),
//! поэтому `rintl` считает через приведение к целому.

/// `fmal(a, b, c)` = a·b + c (без fused-округления).
#[no_mangle]
pub extern "C" fn fmal(a: f64, b: f64, c: f64) -> f64 {
    a * b + c
}

/// `rintl(x)` — округление к ближайшему целому, половины — к чётному.
#[no_mangle]
pub extern "C" fn rintl(x: f64) -> f64 {
    let truncated = x as i64 as f64; // отбрасывание дробной части (fptosi)
    let frac = x - truncated;
    if frac.abs() > 0.5 {
        truncated + frac.signum()
    } else if frac.abs() < 0.5 {
        truncated
    } else if (truncated as i64) % 2 == 0 {
        truncated
    } else {
        truncated + frac.signum()
    }
}

