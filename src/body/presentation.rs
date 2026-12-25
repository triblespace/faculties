//! Textual UX only; callers can use all observations without an emitter.
use super::device::{ActionReceipt, Felt, PoseObservation};
use super::{CaptureReceipt, CaptureSummary, IntentObservation};
use crate::out::Out;
use anyhow::Result;
use hifitime::efmt::{consts::ISO8601, Formatter};
use hifitime::Epoch;
use triblespace::prelude::Id;

pub fn format_time(tai_ns: i128) -> String {
    const NANOS_PER_CENTURY: i128 = 3_155_760_000_000_000_000;
    let centuries = (tai_ns / NANOS_PER_CENTURY) as i16;
    let nanos = (tai_ns % NANOS_PER_CENTURY) as u64;
    let dur = hifitime::Duration::from_parts(centuries, nanos);
    let epoch = Epoch::from_tai_duration(dur);
    Formatter::new(epoch, ISO8601).to_string()
}

pub fn pose(value: &PoseObservation, out: &mut Out<'_>) -> Result<()> {
    let state = &value.state;
    let status = value.status.as_ref().unwrap_or(&serde_json::Value::Null);

    let hp = &state["head_pose"];
    let f = |k: &str| hp[k].as_f64().unwrap_or(f64::NAN);
    out.line(format!("head pose:"))?;
    out.line(format!(
        "  position   x={:+.4} y={:+.4} z={:+.4} (m)",
        f("x"),
        f("y"),
        f("z")
    ))?;
    out.line(format!(
        "  rotation   roll={:+.4} pitch={:+.4} yaw={:+.4} (rad)",
        f("roll"),
        f("pitch"),
        f("yaw")
    ))?;
    if let Some(by) = state["body_yaw"].as_f64() {
        out.line(format!("body yaw:    {by:+.4} rad"))?;
    }
    if let Some(ant) = state["antennas_position"].as_array() {
        let vals: Vec<String> = ant
            .iter()
            .map(|v| format!("{:+.4}", v.as_f64().unwrap_or(f64::NAN)))
            .collect();
        out.line(format!("antennas:    [{}] rad", vals.join(", ")))?;
    }
    if let Some(on) = state["torque"].as_bool() {
        out.line(format!(
            "torque:      {}",
            if on { "on" } else { "off (limp)" }
        ))?;
    }
    // live mic-array direction-of-arrival (the touch/sound sense)
    if let Some(d) = value.touch.as_ref() {
        if let Some(a) = d["angle"].as_f64() {
            let sp = if d["speech_detected"].as_bool().unwrap_or(false) {
                " (speech)"
            } else {
                ""
            };
            out.line(format!("audio dir:   {:.0}°{sp}", a.to_degrees()))?;
        }
    }
    if let Some(ts) = state["timestamp"].as_str() {
        out.line(format!("daemon time: {ts}"))?;
    }
    if status["backend"].as_str() == Some("soma") {
        let motors = status["motors"].as_str().unwrap_or("?");
        let cam = status["camera"].as_str().unwrap_or("?");
        out.line(format!("body:        soma, {motors}, camera={cam}"))?;
    }
    if let Some(name) = status["robot_name"].as_str() {
        let st = status["state"].as_str().unwrap_or("?");
        let cam = status["camera_specs_name"].as_str().unwrap_or("?");
        out.line(format!("body:        {name} ({st}), camera={cam}"))?;
    }
    Ok(())
}

pub fn felt(felt: &Felt, out: &mut Out<'_>) -> Result<()> {
    out.line(format!(
        "I felt it — your hand tipped my head {:.0} mrad ({:.1}°).",
        felt.head_deflect * 1000.0,
        felt.head_deflect.to_degrees()
    ))?;
    if felt.angle_max - felt.angle_min > 20.0 {
        out.line(format!(
            "  and I heard it move across the mics, {:.0}–{:.0}°.",
            felt.angle_min, felt.angle_max
        ))?;
    }
    Ok(())
}

pub fn captured(value: &CaptureReceipt, out: &mut Out<'_>) -> Result<()> {
    if let Some((w, h)) = value.dimensions {
        out.line(format!(
            "captured {w}x{h} vision frame ({} KiB)",
            value.bytes / 1024
        ))?;
    } else {
        out.line(format!(
            "captured {} ({} bytes)",
            value.modality, value.bytes
        ))?;
    }
    out.line(format!("  id   {:x}", value.id))?;
    if let Some(note) = &value.note {
        out.line(format!("  note {note}"))?;
    }
    Ok(())
}
pub fn gazed(run: &super::gaze::GazeRun, id: Id, out: &mut Out<'_>) -> Result<()> {
    let deg = f64::to_degrees;
    out.line(format!(
        "gaze at ({:.1}, {:.1}): {} after {} move{} (bound {:.1}° per axis, tolerance {:.2}°)",
        run.pixel[0],
        run.pixel[1],
        match run.outcome {
            super::gaze::Outcome::OutOfReach(axis) => format!("out_of_reach ({})", axis.word()),
            outcome => outcome.word().to_owned(),
        },
        run.moves.len(),
        if run.moves.len() == 1 { "" } else { "s" },
        deg(run.settings.max_step),
        deg(run.settings.tolerance),
    ))?;
    out.line(format!("  id   {id:x}"))?;
    if let Some(why) = &run.stopped {
        out.line(format!("  stopped: {why}"))?;
    }
    for (i, m) in run.moves.iter().enumerate() {
        let [_, _, _, _, pitch, yaw] = soma_client::gaze::xyz_rpy(&m.step.pose);
        let (Some(settled), Some(realised)) = (&m.settled, m.realised()) else {
            out.line(format!(
                "  {}. commanded yaw {:+.2}° pitch {:+.2}°{}, delivery {}, no readback",
                i + 1,
                deg(yaw),
                deg(pitch),
                if m.step.clamped { " (clamped)" } else { "" },
                m.delivery.word(),
            ))?;
            continue;
        };
        let [_, _, _, _, s_pitch, s_yaw] = soma_client::gaze::xyz_rpy(&settled.pose);
        let seen = match (
            m.found(),
            m.prediction_error(),
            run.prediction_error_angle(m),
            run.off_centre(m),
        ) {
            (Some(f), Some(r), Some(a), Some(c)) => format!(
                "found ({:.1}, {:.1}) score {:.2}, {:.2}° off centre (prediction error ({:+.1}, {:+.1}) px = {:.2}°)",
                f.at[0], f.at[1], f.score, deg(c), r[0], r[1], deg(a)
            ),
            _ => match (m.search, &m.fresh) {
                (_, None) => "no fresh frame".to_owned(),
                (Some(s), _) if s.best.is_finite() => format!("not found (best score {:.2})", s.best),
                _ => "not found".to_owned(),
            },
        };
        let [c_yaw, c_pitch] = m.commanded();
        let [r_yaw, r_pitch] = realised;
        out.line(format!(
            "  {}. commanded yaw {:+.2}° pitch {:+.2}°{}, settled yaw {:+.2}° pitch {:+.2}° \
             (moved {:+.2}° of {:+.2}°, {:+.2}° of {:+.2}°): {seen}",
            i + 1,
            deg(yaw),
            deg(pitch),
            if m.step.clamped { " (clamped)" } else { "" },
            deg(s_yaw),
            deg(s_pitch),
            deg(r_yaw),
            deg(c_yaw),
            deg(r_pitch),
            deg(c_pitch),
        ))?;
    }
    Ok(())
}
pub fn intent_set(value: &IntentObservation, out: &mut Out<'_>) -> Result<()> {
    out.line(format!(
        "  intent {} set: {}",
        &format!("{:x}", value.id)[..12],
        value.text
    ))
}
pub fn intent(value: Option<&IntentObservation>, out: &mut Out<'_>) -> Result<()> {
    match value {
        Some(value) => out.line(&value.text),
        None => out.line("(no intent yet — gemma hasn't reasoned anything)"),
    }
}
pub fn intent_with_meta(value: Option<&IntentObservation>, out: &mut Out<'_>) -> Result<()> {
    match value {
        Some(value) => {
            out.line(format!("id: {:x}", value.id))?;
            out.line(format!("tai_ns: {}", value.tai_ns))?;
            out.line(format!("created_at: {}", format_time(value.tai_ns)))?;
            out.line("")?;
            out.line(&value.text)
        }
        None => out.line("none"),
    }
}
pub fn list(rows: &[CaptureSummary], out: &mut Out<'_>) -> Result<()> {
    if rows.is_empty() {
        return out
            .line("no captures yet — `body look` keeps a frame, `body feel --keep` a touch.");
    }
    for row in rows {
        let suffix = if row.note.is_empty() {
            String::new()
        } else {
            format!("  — {}", row.note)
        };
        out.line(format!(
            "{}  {:<6}  {}{suffix}",
            &format!("{:x}", row.id)[..12],
            row.modality,
            format_time(row.tai_ns)
        ))?;
    }
    Ok(())
}
pub fn action(receipt: &ActionReceipt, out: &mut Out<'_>) -> Result<()> {
    match receipt {
        ActionReceipt::Snapped => out.line("snapped to pose"),
        ActionReceipt::Moved { duration } => {
            out.line(format!("moved to pose over {:.2}s", duration.as_secs_f64()))
        }
        ActionReceipt::Streamed {
            waypoints,
            interval,
        } => out.line(format!(
            "streamed {waypoints} waypoints @ {:.3}s",
            interval.as_secs_f64()
        )),
    }
}
