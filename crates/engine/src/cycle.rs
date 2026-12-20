//! Preparing a search and acting on it.
//!
//! A dye attempt is: park the pointer off the grid, grab the gradient (so the
//! image has no legend in it), read the five sample offsets from the client's
//! legend, then search.  Arming is the only part that presses buttons, and the
//! legend decides when: no legend means no colour has been chosen, so Pick Color
//! is safe to press; a live legend means the picker is already armed and the
//! button reads "Start Dyeing", where Cancel is safe and Pick Color is not.
//!
//! Reading the client never raises it: the window is grabbed with the
//! backend's whole-window capture when it has one (`PrintWindow` on Windows,
//! the client's drawable on X11), so the interface stays visible and usable
//! while a scan runs.

use dyetrace_core::image::{Image, Rgb};
use dyetrace_core::{
    label, markers, offsets, palette, search, CAP_H, CAP_W, MAX_TARGETS, MIN_SLOTS,
};
use dyetrace_platform::traits::{GameWindow, Mouse, Rect, Screen, WindowId};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::Duration;

/// How long to wait for the dye palette to appear.
const GRADIENT_WAIT: Duration = Duration::from_millis(1000);
/// How long to wait for the client to redraw after an action.
const SETTLE: Duration = Duration::from_millis(100);
/// How many times to nudge the pointer while waiting for the legend.
const LEGEND_TRIES: usize = 8;
/// How often a wait for the client to redraw looks again, and how many looks it
/// gets: about half a second before a click is called swallowed.
const GRAB_PAUSE: Duration = Duration::from_millis(60);
const GRAB_TRIES: usize = 10;
/// How many looks are spent waiting for the button's label to change.
const LABEL_TRIES: usize = 15;
/// How many Pick Color presses one attempt may make before giving up.
const MAX_PRESSES: usize = 2;
/// A grab below this percentage of saturated pixels is not a dye palette.
pub const MIN_GRADIENT: u32 = 25;

#[derive(Clone, Debug)]
pub struct Options {
    pub colour: Rgb,
    pub variance: u8,
    /// How many of the five samples must hold the colour.
    pub slots: usize,
    /// Slots that must hold the colour, numbered the way the dye window numbers
    /// its previews.  When any are chosen they take priority over `slots`: only
    /// those samples are asked for the colour, and every one must match.
    pub slots_only: Vec<usize>,
    /// Offsets of the client's Pick Color / Cancel buttons from the palette.
    pub pick_x: i32,
    pub cancel_x: i32,
    pub button_y: i32,
    pub max_cycles: usize,
    /// Search and report, but never click the gradient.
    pub dry_run: bool,
    /// Optional flag the caller can raise to abandon a long job.
    pub stop: Option<Arc<AtomicBool>>,
}

impl Options {
    /// Has the caller asked us to stop?
    pub fn halted(&self) -> bool {
        self.stop
            .as_ref()
            .map(|flag| flag.load(Ordering::Relaxed))
            .unwrap_or(false)
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            colour: Rgb::black(),
            variance: 0,
            slots: 1,
            slots_only: Vec::new(),
            pick_x: 147,
            cancel_x: 231,
            button_y: 397,
            max_cycles: 20,
            dry_run: false,
            stop: None,
        }
    }
}

#[derive(Debug)]
pub enum Outcome {
    Matched {
        cycles: usize,
        x: i32,
        y: i32,
        /// How many of the samples the search looked at held the colour.
        count: usize,
        /// How many samples the search looked at.
        samples: usize,
        /// Whether the search was limited to the chosen slots.
        chosen_only: bool,
        clicked: bool,
    },
    Exhausted {
        cycles: usize,
    },
    NoClient,
    PointerLost {
        cycles: usize,
    },
}

/// One prepared search: the grabbed gradient, the offset table and the result.
#[derive(Clone, Debug)]
pub struct Scan {
    /// The client's window rectangle.
    pub rect: Rect,
    /// The palette's top-left inside `rect`.
    pub origin: (i32, i32),
    /// The gradient as grabbed, without the legend.
    pub grid: Image,
    /// Where the pointer was when the offsets were read, in palette pixels.
    pub pointer: (i32, i32),
    /// Legend boxes found, in palette pixels.
    pub boxes: Vec<(i32, i32)>,
    /// Sample offsets relative to the pointer, in the client's slot order.
    pub table: Vec<(i32, i32)>,
    /// The slot each entry of `table` belongs to, numbered the way the dye
    /// window numbers its previews: 0 is the sample under the pointer, 1 and 2
    /// are above it, 3 and 4 below.
    pub slots: Vec<usize>,
    /// A coarse fingerprint of `grid`, so a later grab can tell whether the
    /// same roll of colours is still on screen.
    pub signature: Vec<u8>,
    /// How many samples the search actually looked at.
    pub asked: usize,
    /// Best candidate and its score.
    pub best: Option<search::Match>,
    /// Whether this scan had to arm the picker itself.
    pub armed: bool,
}

impl Scan {
    /// Screen position of a palette pixel.
    pub fn to_screen(&self, x: i32, y: i32) -> (i32, i32) {
        (
            self.rect.x + self.origin.0 + x,
            self.rect.y + self.origin.1 + y,
        )
    }

    /// The preview: white with red where the colour is.
    pub fn hit_map(&self, colour: Rgb, variance: u8) -> Vec<u32> {
        search::hit_map(&self.grid, colour, variance)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanFail {
    /// No window of the client's class.
    NoClient,
    /// The dye window is not on screen, or its palette cannot be found.
    NoGradient,
    /// The pointer could not be placed.
    Pointer,
    /// The picker was armed twice and never drew its legend.
    NoLegend,
    /// The dye button's label could not be read, so nothing could be pressed.
    ButtonUnknown,
}

struct Board {
    rect: Rect,
    origin: (i32, i32),
}

struct Prepared {
    board: Board,
    grid: Image,
    pointer: (i32, i32),
    boxes: Vec<(i32, i32)>,
    table: Vec<(i32, i32)>,
    slots: Vec<usize>,
    armed: bool,
}

/// The client's window rectangle together with a grab of its contents.
fn window_frame(
    window: &dyn GameWindow,
    screen: &dyn Screen,
    id: WindowId,
) -> Option<(Rect, Image)> {
    let rect = window.rect(id)?;
    if let Some(image) = screen.capture_window(id) {
        return Some((rect, image));
    }
    let image = screen.capture(rect.x, rect.y, rect.w as u32, rect.h as u32)?;
    Some((rect, image))
}

/// Cut the palette out of a window frame.
fn palette_grab(frame: &Image, origin: (i32, i32)) -> Option<Image> {
    frame.sub_image(origin.0, origin.1, CAP_W, CAP_H)
}

/// Grab the palette, retrying briefly.
///
/// A capture taken immediately after a click can still show the frame before the
/// redraw that the click caused - Pick Color rolls a new palette - so a single
/// grab is not enough to judge whether the palette is there.
fn settled_grab(
    window: &dyn GameWindow,
    screen: &dyn Screen,
    id: WindowId,
    origin: (i32, i32),
    log: &mut dyn FnMut(&str),
) -> Option<Image> {
    for attempt in 0..GRAB_TRIES {
        if attempt > 0 {
            sleep(GRAB_PAUSE);
        }
        match window_frame(window, screen, id) {
            Some((_, frame)) => match palette_grab(&frame, origin) {
                Some(crop) => {
                    let pct = palette::gradient_percent(&crop);
                    log(&format!("    grab {attempt}: gradient {pct}%"));
                    if pct >= MIN_GRADIENT {
                        return Some(crop);
                    }
                }
                None => log(&format!(
                    "    grab {attempt}: palette rect outside the {}x{} frame",
                    frame.width(),
                    frame.height()
                )),
            },
            None => log(&format!("    grab {attempt}: window frame unavailable")),
        }
    }
    log("    the palette did not settle after the click");
    None
}

/// Wait for the button's label to stop reading "Start Dyeing".
///
/// The click itself is quick; what varies is how long the client takes to
/// repaint the label.  Polling ends as soon as it changes, rather than guessing
/// a fixed settle that is either too short - the click looks swallowed - or too
/// long, which is a fifth of a second on every cycle.
fn wait_for_label(
    window: &dyn GameWindow,
    screen: &dyn Screen,
    id: WindowId,
    origin: (i32, i32),
) -> Option<label::Label> {
    let mut last = None;

    for _ in 0..LABEL_TRIES {
        sleep(GRAB_PAUSE);
        let Some((_, frame)) = window_frame(window, screen, id) else {
            continue;
        };
        let label = label::read(&frame, origin);
        if label != label::Label::StartDyeing {
            return Some(label);
        }
        last = Some(label);
    }

    last
}

/// The corner the palette was last found at.
///
/// It does not move while the dye window stays put, and finding it costs a
/// capture plus a search of that capture - which every attempt would pay before
/// it could press anything.
fn remembered_origin() -> Option<(i32, i32)> {
    LAST_ORIGIN.lock().ok().and_then(|slot| *slot)
}

fn remember_origin(origin: (i32, i32)) {
    if let Ok(mut slot) = LAST_ORIGIN.lock() {
        *slot = Some(origin);
    }
}

static LAST_ORIGIN: Mutex<Option<(i32, i32)>> = Mutex::new(None);

/// The palette's corner in a frame: a remembered one if it still holds a
/// gradient, otherwise a search of the whole frame.
fn origin_in(frame: &Image, hint: Option<(i32, i32)>) -> Option<(i32, i32)> {
    if let Some(origin) = hint {
        if holds_palette(frame, origin) {
            return Some(origin);
        }
    }

    let origin = palette::find_square_field(frame).or_else(|| palette::find_field(frame))?;
    if holds_palette(frame, origin) {
        Some(origin)
    } else {
        None
    }
}

/// Is the palette at this corner?  The gradient has to fill the square and the
/// dye form's black line has to be around it, so a remembered corner that has
/// become an inventory window is not mistaken for the palette.
fn holds_palette(frame: &Image, origin: (i32, i32)) -> bool {
    if !palette::has_frame(frame, origin) {
        return false;
    }
    match palette_grab(frame, origin) {
        Some(image) => palette::gradient_percent(&image) >= MIN_GRADIENT,
        None => false,
    }
}

/// Wait until the palette is on screen and looks like a gradient.
pub fn locate(
    window: &dyn GameWindow,
    screen: &dyn Screen,
    id: WindowId,
) -> Option<(Rect, (i32, i32))> {
    let attempts = (GRADIENT_WAIT.as_millis() / 100).max(1) as usize;

    for attempt in 0..attempts {
        if attempt > 0 {
            sleep(Duration::from_millis(100));
        }
        if let Some((rect, frame)) = window_frame(window, screen, id) {
            // What the backend last saw first, then this process's own record:
            // either is checked against the frame, so a stale corner costs one
            // grab rather than a wrong answer.
            let hint = screen.origin_hint().or_else(remembered_origin);
            if let Some(origin) = origin_in(&frame, hint) {
                remember_origin(origin);
                return Some((rect, origin));
            }
        }
    }

    None
}

fn button(board: &Board, offset_x: i32, offset_y: i32) -> (i32, i32) {
    (
        board.rect.x + board.origin.0 + offset_x,
        board.rect.y + board.origin.1 + offset_y,
    )
}

/// Where the pointer waits between clicks: clear of the grid and clear of both
/// buttons, but still inside the dye form - a pointer left in the game world is
/// taken over by the camera and wanders off on its own.
const PARK_DX: i32 = 128;
const PARK_DY: i32 = 300;

/// Park the pointer, with a small nudge so the motion is real.
///
/// The client only redraws its legend, its button label and its hover highlight
/// in response to pointer movement, so a pointer that is simply left in place
/// leaves the last state on screen.
fn park(mouse: &dyn Mouse, board: &Board) -> bool {
    let (x, y) = button(board, PARK_DX, PARK_DY);
    if !mouse.move_to(x, y) {
        return false;
    }
    sleep(Duration::from_millis(70));
    mouse.nudge(2, 1);
    sleep(Duration::from_millis(40));
    mouse.nudge(-2, -1);
    sleep(Duration::from_millis(70));
    true
}

fn pointer_on_palette(mouse: &dyn Mouse, board: &Board) -> (i32, i32) {
    let (px, py) = mouse.position();
    (
        px - board.rect.x - board.origin.0,
        py - board.rect.y - board.origin.1,
    )
}

/// Move onto the grid and read the offsets from the client's legend.
fn read_offsets(
    window: &dyn GameWindow,
    screen: &dyn Screen,
    mouse: &dyn Mouse,
    id: WindowId,
    board: &Board,
    log: &mut dyn FnMut(&str),
) -> Result<(Vec<(i32, i32)>, (i32, i32), Vec<(i32, i32)>), ScanFail> {
    let mut best: Option<(Vec<(i32, i32)>, (i32, i32), Vec<(i32, i32)>)> = None;

    for attempt in 0..LEGEND_TRIES {
        if attempt == 0 {
            let (cx, cy) = button(board, CAP_W as i32 / 2, CAP_H as i32 / 2);
            log(&format!(
                "    move to ({cx},{cy}); rect ({},{}), origin ({},{})",
                board.rect.x, board.rect.y, board.origin.0, board.origin.1
            ));
            if !mouse.move_to(cx, cy) {
                return Err(ScanFail::Pointer);
            }
            log(&format!("    arrived at {:?}", mouse.position()));
        }

        // A move to the position it is already at produces no motion event, and
        // the client only redraws its legend on real movement.
        let step = 3 + attempt as i32;
        mouse.nudge(step, 2);
        sleep(SETTLE);
        mouse.nudge(-step, -2);
        sleep(Duration::from_millis(60));

        let pointer = pointer_on_palette(mouse, board);
        let Some((_, frame)) = window_frame(window, screen, id) else {
            log(&format!("    hover {attempt}: window frame unavailable"));
            continue;
        };
        let Some(live) = palette_grab(&frame, board.origin) else {
            log(&format!("    hover {attempt}: palette grab unavailable"));
            continue;
        };

        let boxes = markers::detect_boxes(&live, MAX_TARGETS);
        log(&format!(
            "    hover {attempt}: {} boxes, pointer ({},{})",
            boxes.len(),
            pointer.0,
            pointer.1
        ));
        if boxes.len() >= 2 {
            let table = offsets::from_boxes(&boxes, pointer);
            // The client draws all five samples, but one can be clipped by the
            // palette edge; a partial read is kept in case no better one comes,
            // and a full one ends the wait at once.
            if boxes.len() >= MIN_SLOTS {
                return Ok((table, pointer, boxes));
            }
            if best
                .as_ref()
                .map(|(_, _, b)| boxes.len() > b.len())
                .unwrap_or(true)
            {
                best = Some((table, pointer, boxes));
            }
        }
    }

    best.map_or(Err(ScanFail::NoLegend), Ok)
}

/// Park, grab, read the table — and arm the picker if it is not already armed.
///
/// The button's label decides what may be pressed, because the two faces are
/// not interchangeable. White "Pick Color" arms the picker. Grey "Start Dyeing"
/// means a colour has been chosen: pressing it applies the dye, and Cancel is
/// the only safe click. Cancel while the label still says "Pick Color" closes
/// the dye window - which is how an attempt was lost to a blind "reset" click.
///
/// So each press is gated on a fresh reading of the label, taken from the same
/// grab the gradient comes from:
///
/// * "Pick Color" - press it once, then grab the new roll;
/// * "Start Dyeing" - already armed, press nothing and grab what is there;
/// * unreadable - press nothing and stop.
///
/// A press that leaves no legend behind is retried once, and only after the
/// label has been read again and still says "Pick Color".
fn prepare(
    window: &dyn GameWindow,
    screen: &dyn Screen,
    mouse: &dyn Mouse,
    id: WindowId,
    opts: &Options,
    log: &mut dyn FnMut(&str),
) -> Result<Prepared, ScanFail> {
    // Raise the client before the pointer goes anywhere near it: a background
    // client draws no legend and receives no clicks, so the first attempt used
    // to fail before the switch happened.
    window.focus(id);

    let Some((rect, origin)) = locate(window, screen, id) else {
        return Err(ScanFail::NoGradient);
    };
    let board = Board { rect, origin };
    let button_row = button(&board, opts.pick_x, opts.button_y);

    // Park clear of both the grid and the buttons: the grab must not contain the
    // legend, and a hovered button draws a highlight that hides its label.
    if !park(mouse, &board) {
        return Err(ScanFail::Pointer);
    }

    let mut presses = 0usize;
    let mut frame_misses = 0usize;
    let mut unknown_reads = 0usize;

    loop {
        let Some((_, frame)) = window_frame(window, screen, id) else {
            frame_misses += 1;
            if frame_misses > LABEL_TRIES {
                return Err(ScanFail::NoGradient);
            }
            sleep(GRAB_PAUSE);
            continue;
        };
        frame_misses = 0;
        let label = label::read(&frame, origin);
        if label == label::Label::Unknown {
            unknown_reads += 1;
            if unknown_reads > LABEL_TRIES {
                log("    the button label is unreadable - not pressing anything");
                return Err(ScanFail::ButtonUnknown);
            }
            if unknown_reads == 1 {
                log("    button reads unreadable - waiting");
            }
            sleep(GRAB_PAUSE);
            continue;
        }
        unknown_reads = 0;
        log(&format!("    button reads {}", label.name()));

        let grid = match label {
            label::Label::PickColor => {
                if presses >= MAX_PRESSES {
                    log("    two presses and still no colour chosen - stopping");
                    return Err(ScanFail::NoLegend);
                }
                if !mouse.move_to(button_row.0, button_row.1) {
                    return Err(ScanFail::Pointer);
                }
                sleep(Duration::from_millis(50));
                mouse.click();
                presses += 1;
                sleep(Duration::from_millis(150));
                if opts.halted() {
                    return Err(ScanFail::Pointer);
                }
                // Grab before the pointer goes onto the grid: the legend is drawn
                // at the pointer, and the searched image must not contain it.
                park(mouse, &board);
                settled_grab(window, screen, id, origin, log).ok_or(ScanFail::NoGradient)?
            }
            label::Label::StartDyeing => {
                settled_grab(window, screen, id, origin, log).ok_or(ScanFail::NoGradient)?
            }
            label::Label::Unknown => {
                log("    the button label is unreadable - not pressing anything");
                return Err(ScanFail::ButtonUnknown);
            }
        };

        match read_offsets(window, screen, mouse, id, &board, log) {
            Ok((table, pointer, boxes)) => {
                // Number the samples the way the client's preview swatches are
                // numbered, so a chosen slot means the same thing to the player
                // and to the search.
                let (table, slots) = offsets::ordered(&table);
                return Ok(Prepared {
                    board,
                    grid,
                    pointer,
                    boxes,
                    table,
                    slots,
                    armed: presses > 0,
                });
            }
            Err(ScanFail::NoLegend) if label == label::Label::PickColor => continue,
            Err(other) => return Err(other),
        }
    }
}

/// Prepare one search and report the best candidate, without clicking anything.
pub fn scan_once(
    window: &dyn GameWindow,
    screen: &dyn Screen,
    mouse: &dyn Mouse,
    opts: &Options,
) -> Result<Scan, ScanFail> {
    let id = window.find().ok_or(ScanFail::NoClient)?;
    let prep = prepare(window, screen, mouse, id, opts, &mut |_: &str| {})?;
    let need = need_for(opts, &prep);
    let best =
        search::search_need(&prep.grid, &prep.table, &need, opts.variance).map(|found| found.at);
    let signature = prep.grid.signature();

    Ok(Scan {
        rect: prep.board.rect,
        origin: prep.board.origin,
        grid: prep.grid,
        pointer: prep.pointer,
        boxes: prep.boxes,
        table: prep.table,
        slots: prep.slots,
        signature,
        asked: need.asked(),
        best,
        armed: prep.armed,
    })
}

/// Discard the chosen colour, and confirm that the client took the click.
///
/// Cancel is only safe while the button reads "Start Dyeing", which `prepare`
/// has just established from the legend.  The click is repeated once because a
/// click sent the instant the pointer lands is sometimes swallowed; the label is
/// read back after each try, and a button that still reads "Start Dyeing" means
/// the colour is still chosen.
fn cancel_roll(
    window: &dyn GameWindow,
    screen: &dyn Screen,
    mouse: &dyn Mouse,
    id: WindowId,
    board: &Board,
    opts: &Options,
    log: &mut dyn FnMut(&str),
) -> bool {
    for _ in 0..2 {
        let (cx, cy) = button(board, opts.cancel_x, opts.button_y);
        if !mouse.move_to(cx, cy) {
            return false;
        }
        // Let the client register the hover before the button press.
        sleep(Duration::from_millis(120));
        mouse.click();
        if opts.halted() {
            return false;
        }

        // The label changes as soon as the client has taken the click; how long
        // that takes is the client's business, so it is waited for rather than
        // guessed at.
        let Some(label) = wait_for_label(window, screen, id, board.origin) else {
            return false;
        };
        log(&format!(
            "    after cancel the button reads {}",
            label.name()
        ));
        if label != label::Label::StartDyeing {
            return true;
        }
    }
    false
}

/// What the search has to satisfy for these options.  Chosen slots are resolved
/// through the scan's slot map, so a partial read cannot shift them.
fn need_for(opts: &Options, prep: &Prepared) -> search::Need {
    let chosen: Vec<usize> = opts
        .slots_only
        .iter()
        .filter_map(|slot| prep.slots.iter().position(|mine| mine == slot))
        .collect();
    search::plan(prep.table.len(), opts.colour, opts.slots, &chosen)
}

/// "2/3 chosen slots hold" or "2/5 samples hold".  `chosen_only` says whether
/// the search was limited to the chosen slots, which is the only case where the
/// count is over them rather than over every sample.
pub fn found_phrase(count: usize, asked: usize, chosen_only: bool) -> String {
    if chosen_only {
        format!("{count}/{asked} chosen slots hold")
    } else {
        format!("{count}/{asked} samples hold")
    }
}

/// Run the full cycle until a match is clicked, the colour runs out, or the
/// dye window closes.
pub fn run(
    window: &dyn GameWindow,
    screen: &dyn Screen,
    mouse: &dyn Mouse,
    opts: &Options,
    mut report: impl FnMut(&str),
) -> Outcome {
    let Some(id) = window.find() else {
        report("no client window (class \"Mabinogi\")");
        return Outcome::NoClient;
    };

    // Switch to the client before looking for anything. Its palette is drawn on
    // its own window, so starting from a background window only burned a full
    // locate timeout before the switch that was going to happen anyway.
    report("  switching to the client");
    window.focus(id);

    if locate(window, screen, id).is_none() {
        report("no gradient - open the dye window and leave it visible");
        return Outcome::NoClient;
    }

    let mut cycles = 0usize;

    while cycles < opts.max_cycles {
        if opts.halted() {
            report("stopped");
            return Outcome::Exhausted { cycles };
        }
        cycles += 1;

        let prep = match prepare(window, screen, mouse, id, opts, &mut |line: &str| {
            report(line)
        }) {
            Ok(p) => p,
            Err(ScanFail::NoGradient) => {
                // A roll or a redraw can hide the palette for a moment.  Wait
                // for it to come back; only call the window gone once it stays
                // missing for a full locate timeout.
                report(&format!("cycle {cycles}: palette missing - waiting for it"));
                if locate(window, screen, id).is_none() {
                    report("no gradient - the dye window is closed or hidden");
                    return Outcome::NoClient;
                }
                continue;
            }
            Err(ScanFail::NoClient) => return Outcome::NoClient,
            Err(ScanFail::Pointer) => {
                report("pointer could not be placed");
                return Outcome::PointerLost { cycles };
            }
            Err(ScanFail::NoLegend) => {
                // One roll without a readable legend is not a reason to end a
                // long run: drop the chosen colour if the button shows one, or
                // just try the same idle window again.
                report(&format!("cycle {cycles}: no legend - rolling on"));
                if let Some((rect, origin)) = locate(window, screen, id) {
                    if let Some((_, frame)) = window_frame(window, screen, id) {
                        if label::read(&frame, origin) == label::Label::StartDyeing {
                            let board = Board { rect, origin };
                            if !cancel_roll(window, screen, mouse, id, &board, opts, &mut |line| {
                                report(line)
                            }) {
                                report("  the cancel click did not take - stopping");
                                return Outcome::Exhausted { cycles };
                            }
                        }
                    }
                }
                sleep(Duration::from_millis(100));
                continue;
            }
            Err(ScanFail::ButtonUnknown) => {
                report(&format!(
                    "cycle {cycles}: cannot read the dye button - stopping without pressing it"
                ));
                return Outcome::NoClient;
            }
        };

        if prep.armed {
            report("  pressed Pick Color to arm the picker");
        }
        report(&format!(
            "cycle {cycles}: {} slots (pointer {},{})",
            prep.table.len(),
            prep.pointer.0,
            prep.pointer.1
        ));

        let need = need_for(opts, &prep);
        // A search limited to the chosen slots reports against them; otherwise
        // the count is over all the samples that were asked.
        let chosen_only = need.asked() < prep.table.len();
        if let Some(found) = search::search_need(&prep.grid, &prep.table, &need, opts.variance) {
            report(&format!(
                "  best=({},{}) {} need {}{}",
                found.at.x,
                found.at.y,
                found_phrase(found.at.count, need.asked(), chosen_only),
                need.count,
                if found.met { "" } else { " - short of it" }
            ));

            if found.met && prep.table.len() >= MIN_SLOTS {
                window.focus(id);
                let (mx, my) = button(&prep.board, found.at.x, found.at.y);
                if !mouse.move_to(mx, my) {
                    report("  pointer did not reach the match - not clicking");
                    return Outcome::PointerLost { cycles };
                }
                sleep(Duration::from_millis(120));
                if !opts.dry_run {
                    mouse.click();
                }
                report(&format!(
                    "  {} ({mx},{my})",
                    if opts.dry_run {
                        "would click"
                    } else {
                        "clicked"
                    }
                ));
                return Outcome::Matched {
                    cycles,
                    x: mx,
                    y: my,
                    count: found.at.count,
                    samples: need.asked(),
                    chosen_only: chosen_only,
                    clicked: !opts.dry_run,
                };
            }
        }

        // Reaching here means the legend was live, so the button reads "Start
        // Dyeing": Cancel discards the colour and rolls a new one, which is the
        // only state in which that click is safe.
        report("  no place holds enough of the colour - cancelling");
        window.focus(id);
        if !cancel_roll(
            window,
            screen,
            mouse,
            id,
            &prep.board,
            opts,
            &mut |line: &str| report(line),
        ) {
            report("  the cancel click did not take - stopping");
            return Outcome::Exhausted { cycles };
        }
    }

    Outcome::Exhausted { cycles }
}
