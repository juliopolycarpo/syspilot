//! Sensor and device names in the app's language. The sensor worker names
//! its readings in English ([`SensorInfo::label`], [`DeviceInfo::name`]); the
//! generic ones, such as "Temperature" or "Memory", are worded here. A
//! hardware name (a processor's brand, a chip's pin such as `SYSTIN`, an ACPI
//! zone) is the same in every language and stays as it is.

use std::borrow::Cow;

use syspilot_proto::sensor::{DeviceInfo, SensorInfo};
use syspilot_text::{Language, Text};

/// The label of `sensor` in `language`.
pub fn sensor_label(sensor: &SensorInfo, language: Language) -> Cow<'_, str> {
    label_text(&sensor.label, language)
}

/// The name of `device` in `language`.
pub fn device_name(device: &DeviceInfo, language: Language) -> Cow<'_, str> {
    let text = match device.name.as_str() {
        "Memory" => Text { en: "Memory", pt_br: "Memória", es: "Memoria", fr: "Mémoire" },
        "Battery" => Text { en: "Battery", pt_br: "Bateria", es: "Batería", fr: "Batterie" },
        "Volumes" => Text { en: "Volumes", pt_br: "Volumes", es: "Volúmenes", fr: "Volumes" },
        "ACPI thermal zones" => Text {
            en: "ACPI thermal zones",
            pt_br: "Zonas térmicas ACPI",
            es: "Zonas térmicas ACPI",
            fr: "Zones thermiques ACPI",
        },
        _ => return Cow::Borrowed(&device.name),
    };
    Cow::Borrowed(language.pick(text))
}

/// A sensor label in `language`: one of the worker's fixed labels, or a
/// numbered one ("Core 2", "Fan 1 duty", "C: used"); anything else as it is.
fn label_text(label: &str, language: Language) -> Cow<'_, str> {
    if language == Language::English {
        return Cow::Borrowed(label);
    }
    if let Some(text) = fixed_label(label) {
        return Cow::Borrowed(language.pick(text));
    }
    numbered_label(label, language).map_or(Cow::Borrowed(label), Cow::Owned)
}

fn fixed_label(label: &str) -> Option<Text<&'static str>> {
    Some(match label {
        "Total" => Text { en: "Total", pt_br: "Uso total", es: "Uso total", fr: "Charge totale" },
        "Load" => Text { en: "Load", pt_br: "Uso", es: "Uso", fr: "Charge" },
        "Clock" => Text { en: "Clock", pt_br: "Frequência", es: "Frecuencia", fr: "Fréquence" },
        "Package" => {
            Text { en: "Package", pt_br: "Pacote", es: "Paquete", fr: "Package processeur" }
        }
        "Package power" => Text {
            en: "Package power",
            pt_br: "Potência do pacote",
            es: "Potencia del paquete",
            fr: "Puissance du package processeur",
        },
        "Cores power" => Text {
            en: "Cores power",
            pt_br: "Potência dos núcleos",
            es: "Potencia de los núcleos",
            fr: "Puissance des cœurs",
        },
        "DRAM power" => Text {
            en: "DRAM power",
            pt_br: "Potência da DRAM",
            es: "Potencia de la DRAM",
            fr: "Puissance de la DRAM",
        },
        "Hottest core" => Text {
            en: "Hottest core",
            pt_br: "Núcleo mais quente",
            es: "Núcleo más caliente",
            fr: "Cœur le plus chaud",
        },
        "Used" => Text { en: "Used", pt_br: "Em uso", es: "En uso", fr: "Utilisée" },
        "Available" => {
            Text { en: "Available", pt_br: "Disponível", es: "Disponible", fr: "Disponible" }
        }
        "Committed" => {
            Text { en: "Committed", pt_br: "Confirmada", es: "Confirmada", fr: "Validée" }
        }
        "Temperature" => {
            Text { en: "Temperature", pt_br: "Temperatura", es: "Temperatura", fr: "Température" }
        }
        "Fan" => Text { en: "Fan", pt_br: "Ventoinha", es: "Ventilador", fr: "Ventilateur" },
        "Dedicated memory used" => Text {
            en: "Dedicated memory used",
            pt_br: "Memória dedicada em uso",
            es: "Memoria dedicada en uso",
            fr: "Mémoire dédiée utilisée",
        },
        "Download" => Text { en: "Download", pt_br: "Download", es: "Descarga", fr: "Réception" },
        "Upload" => Text { en: "Upload", pt_br: "Upload", es: "Subida", fr: "Envoi" },
        "Read" => Text { en: "Read", pt_br: "Leitura", es: "Lectura", fr: "Lecture" },
        "Write" => Text { en: "Write", pt_br: "Gravação", es: "Escritura", fr: "Écriture" },
        "Life remaining" => Text {
            en: "Life remaining",
            pt_br: "Vida útil restante",
            es: "Vida útil restante",
            fr: "Durée de vie restante",
        },
        "Charge" => Text { en: "Charge", pt_br: "Carga", es: "Carga", fr: "Charge" },
        "Charge or discharge power" => Text {
            en: "Charge or discharge power",
            pt_br: "Potência de carga ou descarga",
            es: "Potencia de carga o descarga",
            fr: "Puissance de charge ou de décharge",
        },
        "Motherboard" => {
            Text { en: "Motherboard", pt_br: "Placa-mãe", es: "Placa base", fr: "Carte mère" }
        }
        "CPU fan" => Text {
            en: "CPU fan",
            pt_br: "Ventoinha do processador",
            es: "Ventilador del procesador",
            fr: "Ventilateur du processeur",
        },
        "Case fan" => Text {
            en: "Case fan",
            pt_br: "Ventoinha do gabinete",
            es: "Ventilador de la caja",
            fr: "Ventilateur du boîtier",
        },
        "Rear fan" => Text {
            en: "Rear fan",
            pt_br: "Ventoinha traseira",
            es: "Ventilador trasero",
            fr: "Ventilateur arrière",
        },
        "Front fan" => Text {
            en: "Front fan",
            pt_br: "Ventoinha frontal",
            es: "Ventilador frontal",
            fr: "Ventilateur avant",
        },
        _ => return None,
    })
}

/// "Core 2", "Thread 5", "Fan 1", "Fan 1 duty", "Temperature 3" and
/// "C: used" in `language`. The number is the worker's.
fn numbered_label(label: &str, language: Language) -> Option<String> {
    if let Some(letter) = label.strip_suffix(": used") {
        return Some(match language {
            Language::English => format!("{letter}: used"),
            Language::PortugueseBrazil => format!("{letter}: em uso"),
            Language::Spanish => format!("{letter}: en uso"),
            Language::French => format!("{letter}: utilisé"),
        });
    }
    let (word, number) = label.split_once(' ')?;
    if let Some(number) = number.strip_suffix(" duty") {
        number.parse::<u32>().ok()?;
        return (word == "Fan").then(|| match language {
            Language::English => format!("Fan {number} duty"),
            Language::PortugueseBrazil => format!("Ciclo da ventoinha {number}"),
            Language::Spanish => format!("Ciclo del ventilador {number}"),
            Language::French => format!("Cycle du ventilateur {number}"),
        });
    }
    number.parse::<u32>().ok()?;
    let text = match word {
        "Core" => Text { en: "Core", pt_br: "Núcleo", es: "Núcleo", fr: "Cœur" },
        "Thread" => Text { en: "Thread", pt_br: "Thread", es: "Hilo", fr: "Thread" },
        "Fan" => Text { en: "Fan", pt_br: "Ventoinha", es: "Ventilador", fr: "Ventilateur" },
        "Temperature" => {
            Text { en: "Temperature", pt_br: "Temperatura", es: "Temperatura", fr: "Température" }
        }
        _ => return None,
    };
    Some(format!("{} {number}", language.pick(text)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use syspilot_proto::sensor::{DeviceClass, SensorKind};

    fn sensor(key: &str, label: &str) -> SensorInfo {
        SensorInfo {
            id: 0,
            device: 0,
            key: key.into(),
            label: label.into(),
            kind: SensorKind::Temperature,
            driver: false,
        }
    }

    #[test]
    fn the_workers_fixed_labels_are_worded_in_each_language() {
        let labels = [
            "Total",
            "Load",
            "Clock",
            "Package",
            "Package power",
            "Cores power",
            "DRAM power",
            "Hottest core",
            "Used",
            "Available",
            "Committed",
            "Temperature",
            "Fan",
            "Dedicated memory used",
            "Download",
            "Upload",
            "Read",
            "Write",
            "Life remaining",
            "Charge",
            "Charge or discharge power",
            "Motherboard",
            "CPU fan",
            "Case fan",
        ];
        for label in labels {
            assert_eq!(
                sensor_label(&sensor("any", label), Language::English),
                label,
                "(English {label:?}): expected the worker's own label"
            );
            let reading = sensor("any", label);
            let spanish = sensor_label(&reading, Language::Spanish);
            assert_ne!(spanish, label, "(Spanish {label:?}): expected a translation");
        }
        assert_eq!(sensor_label(&sensor("cpu.load", "Total"), Language::French), "Charge totale");
    }

    #[test]
    fn numbered_labels_keep_their_number_and_hardware_names_stay() {
        let cases = [
            ("Core 3", Language::PortugueseBrazil, "Núcleo 3"),
            ("Thread 12", Language::Spanish, "Hilo 12"),
            ("Fan 2", Language::French, "Ventilateur 2"),
            ("Fan 2 duty", Language::PortugueseBrazil, "Ciclo da ventoinha 2"),
            ("Temperature 4", Language::Spanish, "Temperatura 4"),
            ("C: used", Language::French, "C: utilisé"),
            // Hardware names: a chip's pin, an AMD die, an ACPI zone.
            ("SYSTIN", Language::PortugueseBrazil, "SYSTIN"),
            ("CCD 1", Language::French, "CCD 1"),
            ("_TZ.TZ00", Language::Spanish, "_TZ.TZ00"),
            ("Fan two", Language::Spanish, "Fan two"),
        ];
        for (label, language, expected) in cases {
            assert_eq!(
                sensor_label(&sensor("any", label), language),
                expected,
                "({language:?} {label:?}): expected {expected:?}"
            );
        }
    }

    #[test]
    fn generic_device_names_are_worded_and_hardware_names_stay() {
        let device = |name: &str| DeviceInfo { name: name.into(), class: DeviceClass::Board };
        assert_eq!(device_name(&device("Memory"), Language::PortugueseBrazil), "Memória");
        assert_eq!(
            device_name(&device("ACPI thermal zones"), Language::French),
            "Zones thermiques ACPI"
        );
        assert_eq!(device_name(&device("Battery"), Language::English), "Battery");
        assert_eq!(
            device_name(&device("AMD Ryzen 7 7800X3D"), Language::Spanish),
            "AMD Ryzen 7 7800X3D",
            "(a processor's brand): expected it as it is"
        );
    }
}
