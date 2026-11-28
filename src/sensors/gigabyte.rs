//! Core temperature from the motherboard, on Gigabyte boards whose BIOS answers
//! temperature queries over WMI.
//!
//! The BIOS publishes `GSA1_ACPIMethod` in `root\WMI`. It is what Gigabyte's
//! own fan software uses, and what Linux's `gigabyte-wmi` driver reads. Its
//! `ZFCGetCurrentTemp` method (method 0x125) returns one sensor's temperature
//! in whole degrees. That is the only method this file ever calls: the same
//! class also has methods that write to hardware and change voltages.
//!
//! Unlike AMD's library, this needs no AMD software and no extra driver, so it
//! covers PCs that have neither. Windows still requires administrator rights
//! for the query, so it too runs only in the elevated helper. It reports the
//! temperature alone, not package power.

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    CoSetProxyBlanket, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Rpc::{RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE};
use windows::Win32::System::Variant::{
    VARIANT, VT_BSTR, VT_I1, VT_I2, VT_I4, VT_UI1, VT_UI2, VT_UI4, VariantClear,
};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemContext, IWbemLocator, IWbemServices, WBEM_FLAG_FORWARD_ONLY,
    WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_FLAG_RETURN_WBEM_COMPLETE, WBEM_INFINITE, WbemLocator,
};
use windows::core::{BSTR, HSTRING, IUnknown, PCWSTR, Param, w};

use super::CoreReading;
use super::hardware::{BIOS_KEY, reg_string};

const NAMESPACE: &str = r"ROOT\WMI";
const CLASS: &str = "GSA1_ACPIMethod";
const METHOD: &str = "ZFCGetCurrentTemp";

/// Boards whose CPU sensor is known, by product name. Gigabyte numbers the
/// sensors differently from board to board, so an unlisted board is never
/// guessed at.
///
/// - X570 I AORUS PRO WIFI: sensor 2 is the only one that follows CPU load. It
///   rose within a second of one core starting work and fell after, while the
///   other five stayed flat.
const BOARDS: &[(&str, u8)] = &[("X570 I AORUS PRO WIFI", 2)];

/// Which sensor is the CPU on this board, if the board is known.
pub fn cpu_sensor(maker: &str, product: &str) -> Option<u8> {
    if !maker.to_ascii_lowercase().contains("gigabyte") {
        return None;
    }
    let product = product.trim();
    BOARDS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(product))
        .map(|&(_, sensor)| sensor)
}

/// Decodes the BIOS's answer, a signed byte of whole degrees, rejecting what no
/// running CPU reports. A sensor with nothing connected reads -55.
pub fn parse(raw: i32) -> Option<f32> {
    let celsius = f32::from(raw as u8 as i8);
    (5.0..=125.0).contains(&celsius).then_some(celsius)
}

pub struct BoardSensor {
    services: IWbemServices,
    /// The BIOS method's object, as WMI names it.
    path: BSTR,
    method: BSTR,
    /// The method's input. It already holds the sensor number, which never
    /// changes, so every read reuses it.
    input: IWbemClassObject,
}

impl BoardSensor {
    pub fn load() -> Option<Self> {
        let maker = reg_string(BIOS_KEY, w!("BaseBoardManufacturer"))?;
        let product = reg_string(BIOS_KEY, w!("BaseBoardProduct"))?;
        let sensor = cpu_sensor(&maker, &product)?;

        // SAFETY: every COM object is created here and is either kept in the
        // struct or dropped on return. Every pointer passed is to a live local,
        // and the VARIANT's type is set to match the field that is written.
        unsafe {
            // The helper's thread makes no other COM calls, so joining the
            // multithreaded apartment cannot clash with anything. It may have
            // joined already, which is also fine.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let locator: IWbemLocator =
                CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER).ok()?;
            let none = BSTR::new();
            let services = locator
                .ConnectServer(
                    &BSTR::from(NAMESPACE),
                    &none,
                    &none,
                    &none,
                    0,
                    &none,
                    None::<&IWbemContext>,
                )
                .ok()?;
            allow_impersonation(&services).ok()?;

            let mut class = None;
            services
                .GetObject(
                    &BSTR::from(CLASS),
                    WBEM_FLAG_RETURN_WBEM_COMPLETE,
                    None::<&IWbemContext>,
                    Some(&mut class),
                    None,
                )
                .ok()?;
            let (mut inputs, mut outputs) = (None, None);
            class?
                .GetMethod(&HSTRING::from(METHOD), 0, &mut inputs, &mut outputs)
                .ok()?;
            let input = inputs?.SpawnInstance(0).ok()?;
            let mut id = VARIANT::default();
            (*id.Anonymous.Anonymous).vt = VT_UI1;
            (*id.Anonymous.Anonymous).Anonymous.bVal = sensor;
            input.Put(w!("id"), 0, &id, 0).ok()?;

            let instances = services
                .CreateInstanceEnum(
                    &BSTR::from(CLASS),
                    WBEM_FLAG_RETURN_IMMEDIATELY | WBEM_FLAG_FORWARD_ONLY,
                    None::<&IWbemContext>,
                )
                .ok()?;
            // Not every enumerator is a proxy, and one that is not needs no
            // blanket, so a failure here is not a reason to give up.
            let _ = allow_impersonation(&instances);
            let mut first = [None];
            let mut returned = 0u32;
            instances
                .Next(WBEM_INFINITE, &mut first, &mut returned)
                .ok()
                .ok()?;
            if returned != 1 {
                return None;
            }
            let path = string_property(first[0].as_ref()?, w!("__RELPATH"))?;

            let board = Self {
                services,
                path,
                method: BSTR::from(METHOD),
                input,
            };
            // Proves the BIOS answers before the helper settles on this source.
            board.read().is_some().then_some(board)
        }
    }

    pub fn read(&self) -> Option<CoreReading> {
        let mut output = None;
        // SAFETY: the objects are owned by `self`, and `output` outlives the
        // call that fills it.
        let raw = unsafe {
            self.services
                .ExecMethod(
                    &self.path,
                    &self.method,
                    WBEM_FLAG_RETURN_WBEM_COMPLETE,
                    None::<&IWbemContext>,
                    &self.input,
                    Some(&mut output),
                    None,
                )
                .ok()?;
            int_property(output.as_ref()?, w!("value"))?
        };
        Some(CoreReading {
            temp_c: parse(raw)?,
            package_w: None,
            limit_w: None,
        })
    }
}

/// WMI checks the caller's rights by impersonating it, which a proxy only
/// allows once it is told to.
fn allow_impersonation(proxy: impl Param<IUnknown>) -> windows::core::Result<()> {
    // SAFETY: the proxy is a live COM object, and the rest are constants.
    unsafe {
        CoSetProxyBlanket(
            proxy,
            RPC_C_AUTHN_WINNT,
            RPC_C_AUTHZ_NONE,
            PCWSTR::null(),
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        )
    }
}

/// Reads an integer property, whichever integer type WMI chose for it.
fn int_property(object: &IWbemClassObject, name: PCWSTR) -> Option<i32> {
    let mut value = VARIANT::default();
    // SAFETY: `value` is valid for the call, its type is checked before its
    // union is read, and it is cleared before returning.
    unsafe {
        object.Get(name, 0, &mut value, None, None).ok()?;
        let inner = &value.Anonymous.Anonymous;
        let number = match inner.vt {
            VT_UI1 => Some(i32::from(inner.Anonymous.bVal)),
            VT_I1 => Some(i32::from(inner.Anonymous.cVal)),
            VT_I2 => Some(i32::from(inner.Anonymous.iVal)),
            VT_UI2 => Some(i32::from(inner.Anonymous.uiVal)),
            VT_I4 => Some(inner.Anonymous.lVal),
            VT_UI4 => i32::try_from(inner.Anonymous.ulVal).ok(),
            _ => None,
        };
        let _ = VariantClear(&mut value);
        number
    }
}

/// Reads a string property.
fn string_property(object: &IWbemClassObject, name: PCWSTR) -> Option<BSTR> {
    let mut value = VARIANT::default();
    // SAFETY: as in `int_property`. The string is copied before the clear
    // frees the original.
    unsafe {
        object.Get(name, 0, &mut value, None, None).ok()?;
        let inner = &value.Anonymous.Anonymous;
        let text = (inner.vt == VT_BSTR).then(|| (*inner.Anonymous.bstrVal).clone());
        let _ = VariantClear(&mut value);
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_board_reads_its_cpu_from_sensor_2() {
        assert_eq!(
            cpu_sensor("Gigabyte Technology Co., Ltd.", "X570 I AORUS PRO WIFI"),
            Some(2)
        );
    }

    #[test]
    fn board_names_are_matched_without_regard_to_case_or_spaces() {
        assert_eq!(cpu_sensor("GIGABYTE", " x570 i aorus pro wifi "), Some(2));
    }

    #[test]
    fn unlisted_boards_are_not_guessed_at() {
        assert_eq!(
            cpu_sensor("Gigabyte Technology Co., Ltd.", "B550 AORUS ELITE"),
            None
        );
        assert_eq!(
            cpu_sensor("ASUSTeK COMPUTER INC.", "X570 I AORUS PRO WIFI"),
            None
        );
    }

    #[test]
    fn readings_are_whole_degrees() {
        assert_eq!(parse(84), Some(84.0));
        assert_eq!(parse(35), Some(35.0));
    }

    #[test]
    fn an_unconnected_or_implausible_sensor_is_rejected() {
        // -55 as an unsigned byte, which is what a sensor with nothing on it reads.
        assert_eq!(parse(201), None);
        assert_eq!(parse(0), None);
        assert_eq!(parse(127), None);
    }

    /// Run elevated on a listed board with `cargo test -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs administrator rights and a listed Gigabyte board"]
    fn reads_this_boards_cpu() {
        let board = BoardSensor::load().expect("the board sensor should load");
        let reading = board.read().expect("the BIOS should answer");
        println!("CPU {} C", reading.temp_c);
        assert!(reading.package_w.is_none() && reading.limit_w.is_none());
    }
}
