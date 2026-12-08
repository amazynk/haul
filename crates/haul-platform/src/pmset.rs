use crate::PowerSource;

/// Reads the source from `pmset -g batt`, e.g. "Now drawing from 'AC Power'".
pub(crate) fn power_source(output: &str) -> PowerSource {
    let Some(line) = output.lines().find(|l| l.contains("drawing from")) else { return PowerSource::Unknown };
    if line.contains("'AC Power'") {
        PowerSource::Ac
    } else if line.contains("'Battery Power'") || line.contains("'UPS Power'") {
        PowerSource::Battery
    } else {
        PowerSource::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pmset() {
        let ac = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)\t100%; charged; 0:00 remaining\n";
        assert_eq!(power_source(ac), PowerSource::Ac);
        let batt = "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=1)\t80%; discharging\n";
        assert_eq!(power_source(batt), PowerSource::Battery);
        assert_eq!(power_source(""), PowerSource::Unknown);
    }
}
