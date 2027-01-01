// SPDX-License-Identifier: AGPL-3.0-only
//! `broadcast-send` and `broadcast-listen` (station #840, slice E4 of
//! #823): one OCP broadcast item over Mercury's broadcast port, for the S0
//! simulator. `broadcast-send` keys the radio, so it runs in lab mode only
//! (`OCEANMAIL_LAB_MODE=1`); `broadcast-listen` transmits nothing.

use super::{hex, log, Args};
use oceanmail_station::ocp::broadcast::send::{check_call, Carousel, LabOnly, Sender};
use oceanmail_station::ocp::broadcast::{Limits, Listener, BROADCAST_PORT};
use oceanmail_station::ocp::fec::BROADCAST_ITEM_MAX_BAND0;
use std::net::Ipv4Addr;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

/// `broadcast-send --tnc-port P [--bc-port 8100] --mycall CALL --item FILE
/// [--shard 104] [--repairs 10] [--passes 1] [--start-pass 0]
/// [--pass-gap-s 0] [--bandwidth 2300]`: it sets `MYCALL`, then each pass is one `CQFRAME` on the control port,
/// then the item's FEC frames on the broadcast port (the first pass the
/// originals, then `--repairs` repair frames; later passes new repair
/// indices). After each pass it waits `--pass-gap-s`, so the frames are on
/// the air before the next pass or the exit. `--start-pass N` begins at
/// pass N of the same carousel, so a run that goes on after looking at the
/// listeners sends the indices the next pass would have.
pub(super) async fn do_broadcast_send(a: &Args) -> Result<u8, String> {
    let lab = LabOnly::from_env(std::env::var_os("OCEANMAIL_LAB_MODE").as_deref())
        .map_err(|e| e.to_string())?;
    let tnc: u16 = a.num("tnc-port", 0)?;
    if tnc == 0 {
        return Err("broadcast-send needs --tnc-port".into());
    }
    let bc: u16 = a.num("bc-port", BROADCAST_PORT)?;
    let call = a.get("mycall").ok_or("broadcast-send needs --mycall")?;
    let path = a.get("item").ok_or("broadcast-send needs --item FILE")?;
    let item = std::fs::read(path).map_err(|e| format!("--item {path}: {e}"))?;
    let t: usize = a.num("shard", 104)?;
    let repairs: usize = a.num("repairs", 10)?;
    let passes: usize = a.num("passes", 1)?;
    let start: usize = a.num("start-pass", 0)?;
    let gap = Duration::from_secs_f64(a.num("pass-gap-s", 0.0f64)?);
    let bandwidth: u32 = a.num("bandwidth", 2300)?;
    let mut carousel =
        Carousel::new(&item, t, BROADCAST_ITEM_MAX_BAND0).map_err(|e| e.to_string())?;
    for _ in 0..start {
        carousel.next_pass(repairs);
    }
    check_call(call).map_err(|e| e.to_string())?;
    let mut ctl = TcpStream::connect((Ipv4Addr::LOCALHOST, tnc))
        .await
        .map_err(|e| format!("control port {tnc}: {e}"))?;
    ctl.write_all(format!("MYCALL {call}\r").as_bytes())
        .await
        .map_err(|e| format!("control port {tnc}: {e}"))?;
    let bcs = TcpStream::connect((Ipv4Addr::LOCALHOST, bc))
        .await
        .map_err(|e| format!("broadcast port {bc}: {e}"))?;
    let mut sender = Sender::new(lab, ctl, bcs, call, bandwidth).map_err(|e| e.to_string())?;
    log(
        "broadcast",
        &format!(
            "item {} size={} T={t} K={} W={} repairs/pass={repairs} passes={passes}",
            hex(&oceanmail_station::ocp::wire::fingerprint(&item)),
            item.len(),
            carousel.k(),
            carousel.window()
        ),
    );
    for n in start..start + passes {
        let frames = carousel.next_pass(repairs);
        let first = oceanmail_station::ocp::fec::parse_frame(&frames[0]).map(|f| f.index);
        sender
            .send_pass(&frames)
            .await
            .map_err(|e| format!("pass {n}: {e}"))?;
        log(
            "broadcast",
            &format!(
                "pass {n}: CQFRAME {call}, {} frames from index {}",
                frames.len(),
                first.map_or(-1, i64::from)
            ),
        );
        tokio::time::sleep(gap).await;
    }
    Ok(0)
}

/// `broadcast-listen [--bc-port 8100] --out DIR [--items 1]
/// [--timeout-s 0]`: write each item rebuilt from the broadcast port to
/// `DIR/<fingerprint>`, with one log line, and stop after `--items` items
/// (exit 0) or `--timeout-s` seconds (exit 1; 0 waits for ever).
pub(super) async fn do_broadcast_listen(a: &Args) -> Result<u8, String> {
    let bc: u16 = a.num("bc-port", BROADCAST_PORT)?;
    let out = a.get("out").ok_or("broadcast-listen needs --out DIR")?;
    let want: usize = a.num("items", 1)?;
    let timeout: f64 = a.num("timeout-s", 0.0)?;
    std::fs::create_dir_all(out).map_err(|e| format!("--out {out}: {e}"))?;
    let mut l = Listener::connect(bc, Limits::default())
        .await
        .map_err(|e| format!("broadcast port {bc}: {e}"))?;
    let mut got = 0;
    let run = async {
        while got < want {
            match l.next_item().await {
                Ok(Some(item)) => {
                    let fp = hex(&item.fp);
                    std::fs::write(Path::new(out).join(&fp), &item.data)
                        .map_err(|e| format!("{out}/{fp}: {e}"))?;
                    got += 1;
                    log(
                        "broadcast",
                        &format!("rebuilt {fp} size={}", item.data.len()),
                    );
                }
                Ok(None) => return Err("broadcast port closed".to_string()),
                Err(e) => return Err(format!("broadcast port: {e}")),
            }
        }
        Ok(())
    };
    let res = if timeout > 0.0 {
        tokio::time::timeout(Duration::from_secs_f64(timeout), run)
            .await
            .unwrap_or(Ok(()))
    } else {
        run.await
    };
    let c = l.counts();
    log(
        "broadcast",
        &format!(
            "listen end: items={got} shards={} dropped={} not_ocp={} partials={}",
            c.shards,
            c.dropped,
            c.not_ocp,
            l.partials()
        ),
    );
    res?;
    Ok(if got >= want { 0 } else { 1 })
}
