//! The graphics card: its name and size, and the VRAM used by every program together, from the same Windows counters Task Manager shows.
//! ComfyUI's own figure can leave out other programs, and this works for any GPU vendor.

use crate::config::Llama;
use serde::Serialize;

#[derive(Debug, PartialEq, Serialize)]
pub struct Card {
    pub id: String,
    pub name: String,
    pub total: u64,
}

/// Asks llama-server which cards it sees and picks the one the config uses.
pub async fn detect(llama: &Llama) -> Option<Card> {
    let mut command = tokio::process::Command::new(&llama.exe);
    command.arg("--list-devices").kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let limit = std::time::Duration::from_secs(20);
    let output = tokio::time::timeout(limit, command.output())
        .await
        .ok()?
        .ok()?;
    let text = [output.stdout, output.stderr].concat();
    let cards = parse(&String::from_utf8_lossy(&text));
    let mut args = llama.args.iter();
    let wanted = args
        .find(|arg| *arg == "--device" || *arg == "-dev")
        .and_then(|_| args.next())
        .and_then(|list| list.split(',').next());
    let Some(wanted) = wanted else {
        return cards.into_iter().next();
    };
    let ids: Vec<String> = cards.iter().map(|card| card.id.clone()).collect();
    let card = cards.into_iter().find(|card| card.id == wanted);
    if card.is_none() && wanted != "none" {
        tracing::warn!("--device {wanted} does not exist; llama-server sees {ids:?}");
    }
    card
}

/// Lines like `  ROCm0: AMD Radeon RX 9070 XT (16304 MiB, 16152 MiB free)`.
fn parse(text: &str) -> Vec<Card> {
    let card = |line: &str| {
        let (id, rest) = line.trim().split_once(": ")?;
        let (name, memory) = rest.rsplit_once(" (")?;
        let (total, _) = memory.split_once(" MiB, ")?;
        Some(Card {
            id: id.to_owned(),
            name: name.to_owned(),
            total: total.parse::<u64>().ok()? << 20,
        })
    };
    text.lines().filter_map(card).collect()
}

/// Bytes in use on the busiest graphics card.
#[cfg(windows)]
pub fn used() -> Option<u64> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::System::Performance::*;

    let path: Vec<u16> = "\\GPU Adapter Memory(*)\\Dedicated Usage\0"
        .encode_utf16()
        .collect();
    let mut query = null_mut();
    // SAFETY: every pointer outlives its call, the buffer is as large as PDH asked for and aligned
    // for the item type, and only the items PDH says it wrote are read.
    unsafe {
        if PdhOpenQueryW(null(), 0, &mut query) != 0 {
            return None;
        }
        let read = || {
            let mut counter = null_mut();
            if PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut counter) != 0
                || PdhCollectQueryData(query) != 0
            {
                return None;
            }
            let (mut bytes, mut count) = (0, 0);
            let status = PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_LARGE,
                &mut bytes,
                &mut count,
                null_mut(),
            );
            if status != PDH_MORE_DATA {
                return None;
            }
            // The names the items point to are stored behind the items, in the same buffer.
            let size = size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            let mut items: Vec<PDH_FMT_COUNTERVALUE_ITEM_W> =
                Vec::with_capacity((bytes as usize).div_ceil(size));
            let status = PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_LARGE,
                &mut bytes,
                &mut count,
                items.as_mut_ptr(),
            );
            if status != 0 {
                return None;
            }
            items.set_len(count as usize);
            let values = items.iter().map(|item| item.FmtValue.Anonymous.largeValue);
            values.max().and_then(|value| u64::try_from(value).ok())
        };
        let used = read();
        PdhCloseQuery(query);
        used
    }
}

#[cfg(not(windows))]
pub fn used() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_device_list() {
        let text = "Available devices:\r\n  ROCm0: AMD Radeon RX 9070 XT (16304 MiB, 16152 MiB free)\r\n  ROCm1: AMD Radeon(TM) Graphics (12197 MiB, 12112 MiB free)\r\n";
        let cards = parse(text);
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].id, "ROCm0");
        assert_eq!(cards[0].name, "AMD Radeon RX 9070 XT");
        assert_eq!(cards[0].total, 16304 << 20);
        assert_eq!(cards[1].name, "AMD Radeon(TM) Graphics");
    }
}
