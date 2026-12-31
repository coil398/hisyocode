//! Item edits refer back to the JSONL record. Only routing decisions that
//! depended on other turns are stored here, so an old turn can replay alone.

use super::*;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};

#[derive(Clone, Copy)]
pub(super) struct Record {
    pub offset: u64,
    pub len: usize,
    pub order: usize,
}

#[derive(PartialEq, Eq)]
pub(super) enum Change {
    Item {
        slot: usize,
        part: usize,
        prefix: Option<Box<[usize]>>,
    },
    Delta(usize),
    ApprovalReview(usize),
    Push,
    OpenImages(Box<[crate::session::conversation_image::ConversationImage]>),
    PrependAttachment(usize),
    Subagent(usize),
    Hook { slot: usize, started_at: Option<Timestamp> },
    Reject(usize),
}

struct Run {
    source: Record,
    count: usize,
    change: Change,
}

#[derive(Default)]
struct TurnEdits {
    runs: Vec<Run>,
    revision: usize,
}

#[derive(Default)]
pub(super) struct Index(BTreeMap<usize, TurnEdits>);

impl Index {
    pub fn record(&mut self, pos: usize, source: Record, change: Change) {
        let edits = self.0.entry(pos).or_default();
        edits.revision += 1;
        if let Some(last) = edits.runs.last_mut().filter(|last| {
            last.change == change
                && last.source.offset + last.source.len as u64 == source.offset
                && last.source.order + last.count == source.order
        }) {
            last.count += 1;
            last.source.len += source.len;
        } else {
            edits.runs.push(Run {
                source,
                count: 1,
                change,
            });
        }
    }

    pub fn revision(&self, pos: usize) -> usize {
        self.0.get(&pos).map_or(0, |edits| edits.revision)
    }

    pub fn truncate(&mut self, pos: usize) {
        self.0.split_off(&pos);
    }

    pub fn restore(
        &self,
        pos: usize,
        file: &mut (impl Read + Seek),
        turn: &Turn,
    ) -> io::Result<Turn> {
        let mut turn = turn.clone();
        let Some(edits) = self.0.get(&pos) else {
            return Ok(turn);
        };
        if let Some((start, bytes)) = read_ordered_span(file, &edits.runs)? {
            for run in &edits.runs {
                let from = (run.source.offset - start) as usize;
                let to = from + run.source.len;
                let mut slice = bytes.get(from..to).ok_or_else(unexpected_record)?;
                for order in run.source.order..run.source.order + run.count {
                    let split = slice
                        .iter()
                        .position(|&byte| byte == b'\n')
                        .map_or(slice.len(), |at| at + 1);
                    let (line, rest) = slice.split_at(split);
                    slice = rest;
                    let event: ThreadEvent =
                        serde_json::from_slice(line).map_err(io::Error::other)?;
                    apply_change(&mut turn, &event, &run.change, order)?;
                }
                if !slice.is_empty() {
                    return Err(unexpected_record());
                }
            }
            return Ok(turn);
        }
        let mut reader = BufReader::with_capacity(128 * 1024, file);
        let mut offset = None;
        let mut bytes = Vec::new();
        for Run {
            source,
            count,
            change,
        } in &edits.runs
        {
            if offset != Some(source.offset) {
                let buffered_gap = offset
                    .filter(|&previous_end| source.offset >= previous_end)
                    .map(|previous_end| source.offset - previous_end)
                    .filter(|&gap| gap <= reader.buffer().len() as u64)
                    .map(|gap| gap as usize);
                if let Some(gap) = buffered_gap {
                    reader.consume(gap);
                } else {
                    reader.seek(SeekFrom::Start(source.offset))?;
                }
            }
            let mut range = (&mut reader).take(source.len as u64);
            for order in source.order..source.order + count {
                bytes.clear();
                range.read_until(b'\n', &mut bytes)?;
                let event: ThreadEvent =
                    serde_json::from_slice(&bytes).map_err(io::Error::other)?;
                apply_change(&mut turn, &event, change, order)?;
            }
            if range.limit() != 0 {
                return Err(unexpected_record());
            }
            offset = Some(source.offset + source.len as u64);
        }
        Ok(turn)
    }
}

const MAX_RESTORE_SPAN: u64 = 16 * 1024 * 1024;

fn read_ordered_span(
    file: &mut (impl Read + Seek),
    runs: &[Run],
) -> io::Result<Option<(u64, Vec<u8>)>> {
    let (Some(first), Some(last)) = (runs.first(), runs.last()) else {
        return Ok(None);
    };
    if !runs.windows(2).all(|pair| {
        pair[0].source.offset + pair[0].source.len as u64 <= pair[1].source.offset
    }) {
        return Ok(None);
    }
    let start = first.source.offset;
    let end = last.source.offset + last.source.len as u64;
    let payload: u64 = runs.iter().map(|run| run.source.len as u64).sum();
    // 後からの更新で先頭と末尾が離れたときは、あいだの無関係な記録まで読まない。
    if end < start
        || end - start > MAX_RESTORE_SPAN
        || end - start > payload.saturating_mul(2).saturating_add(64 * 1024)
    {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![0; (end - start) as usize];
    file.read_exact(&mut bytes)?;
    Ok(Some((start, bytes)))
}

fn apply_change(
    turn: &mut Turn,
    event: &ThreadEvent,
    change: &Change,
    order: usize,
) -> io::Result<()> {
    match change {
        Change::Item { slot, part, prefix } => {
            let len = turn.items.len();
            if *slot > len || prefix.as_deref().is_some_and(|parts| parts.iter().any(|&part| part >= len)) {
                return Err(unexpected_record());
            }
            let AgentEvent::Item {
                item_id,
                phase,
                kind,
                text,
                exit_code,
                outcome,
                ..
            } = &event.event
            else {
                return Err(unexpected_record());
            };
            let text = item_parts(kind, text)
                .nth(*part)
                .ok_or_else(unexpected_record)?;
            let text = strip_stream_prefix(turn, text, prefix.as_deref());
            apply_item_content(
                turn,
                *slot,
                shown_kind(kind, item_id, text),
                text,
                (*phase, *exit_code, *outcome),
                (order, event.at_ms),
            );
            record_work_item_id(turn, *slot, event.seq, *part);
        }
        Change::ApprovalReview(slot) => {
            let AgentEvent::ApprovalReview { review, .. } = &event.event else {
                return Err(unexpected_record());
            };
            if *slot > turn.items.len() {
                return Err(unexpected_record());
            }
            apply_approval_review(turn, *slot, review, event.at_ms);
        }
        Change::Delta(slot) => {
            if *slot > turn.items.len() {
                return Err(unexpected_record());
            }
            let AgentEvent::Delta { item_id, stream, text, .. } = &event.event else {
                return Err(unexpected_record());
            };
            apply_delta_content(turn, *slot, shown_stream(*stream, item_id), text, order, event.at_ms);
            record_work_item_id(turn, *slot, event.seq, 0);
        }
        Change::Push => push_event_item(turn, event, pushed_item(event).ok_or_else(unexpected_record)?),
        Change::OpenImages(images) => push_event_item(
            turn,
            event,
            TurnItem::OutputImages { images: images.to_vec(), tool: true },
        ),
        Change::PrependAttachment(slot) => {
            if *slot > turn.items.len() {
                return Err(unexpected_record());
            }
            turn.event_ids.shift_work_items(1);
            turn.shift_item_times(*slot, 1);
            turn.items.insert(*slot, pushed_item(event).ok_or_else(unexpected_record)?);
            turn.record_item_time(*slot, event.at_ms);
        }
        Change::Subagent(slot) => {
            update_subagent(turn.items.get_mut(*slot).ok_or_else(unexpected_record)?, event);
            turn.record_item_time(*slot, event.at_ms);
        }
        Change::Hook { slot, started_at } => {
            update_hook(turn.items.get_mut(*slot).ok_or_else(unexpected_record)?, event, *started_at);
            turn.record_item_time(*slot, event.at_ms);
        }
        Change::Reject(slot) => mark_command_rejected(turn.items.get_mut(*slot).ok_or_else(unexpected_record)?),
    }
    Ok(())
}

fn unexpected_record() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "event log changed during history read",
    )
}
