use std::time::Duration;

use egui::{Context, Id};

/// How long an animation waits before its next frame. The window doesn't wait for vsync, so an animation that repaints at once draws as fast as the machine can.
const FRAME_INTERVAL: Duration = Duration::from_millis(8);


/// The last two passes of a viewport in which an animation asked for a frame.
#[derive(Debug, Clone, Copy, Default)]
struct FrameRequests {
    last: Option<u64>,
    before_last: Option<u64>,
}


/// Asks for the next frame of an animation. Input still repaints at once.
pub fn request_frame(ctx: &Context) {
    let pass = ctx.cumulative_pass_nr();
    let id = requests_id(ctx);
    ctx.data_mut(|data| {
        let requests = data.get_temp_mut_or_default::<FrameRequests>(id);
        if requests.last != Some(pass) {
            *requests = FrameRequests { last: Some(pass), before_last: requests.last };
        }
    });
    ctx.request_repaint_after(FRAME_INTERVAL);
}


/// Whether an animation has asked for a frame in this pass.
pub fn frame_requested(ctx: &Context) -> bool {
    requests(ctx).last == Some(ctx.cumulative_pass_nr())
}


/// Seconds an animation moves on by in this frame: the time since the last one, or a typical frame's when the animation starts after a pause. egui's `stable_dt` takes the wait for a frame asked for with `request_frame` for such a pause.
pub fn frame_time(ctx: &Context) -> f32 {
    let previous = ctx.cumulative_pass_nr().checked_sub(1);
    let requests = requests(ctx);
    let running = previous.is_some() && (requests.last == previous || requests.before_last == previous);
    ctx.input(|input| if running { input.unstable_dt } else { input.stable_dt })
}


fn requests(ctx: &Context) -> FrameRequests {
    let id = requests_id(ctx);
    ctx.data(|data| data.get_temp(id)).unwrap_or_default()
}


fn requests_id(ctx: &Context) -> Id {
    Id::unique(("animation_frame_requests", ctx.viewport_id()))
}


#[cfg(test)]
mod tests {
    use egui::{RawInput, ViewportId};

    use super::*;

    /// Runs a frame at `time` and returns what `show` returned and how long egui waits before the next frame.
    fn frame<T>(ctx: &Context, time: f64, show: impl Fn(&Context) -> T) -> (T, Duration) {
        let mut shown = None;
        let output = ctx.run_ui(RawInput { time: Some(time), ..RawInput::default() }, |ui| shown = Some(show(ui.ctx())));
        let delay = output.viewport_output[&ViewportId::ROOT].repaint_delay;
        output.drop_without_applying_deltas();
        (shown.expect("frame shown"), delay)
    }

    /// egui asks for frames of its own while it starts up.
    fn settled() -> Context {
        let ctx = Context::default();
        for step in 0..5 {
            frame(&ctx, f64::from(step) * 0.001, |_| ());
        }
        ctx
    }

    #[test]
    fn frames_of_an_animation_are_paced() {
        let ctx = settled();
        for step in 0..5 {
            let (requested, delay) = frame(&ctx, 1.0 + f64::from(step) * 0.01, |ctx| {
                let before = frame_requested(ctx);
                request_frame(ctx);
                (before, frame_requested(ctx))
            });
            assert_eq!(requested, (false, true));
            assert_eq!(delay, FRAME_INTERVAL);
        }
        let (requested, delay) = frame(&ctx, 1.05, frame_requested);
        assert!(!requested);
        assert_eq!(delay, Duration::MAX);
    }

    #[test]
    fn a_repaint_at_once_wins_over_a_paced_frame() {
        let ctx = settled();
        let (_, delay) = frame(&ctx, 1.0, |ctx| {
            request_frame(ctx);
            ctx.request_repaint();
        });
        assert_eq!(delay, Duration::ZERO);
    }

    #[test]
    fn frame_time_is_the_real_time_between_paced_frames() {
        let ctx = settled();
        let animate = |ctx: &Context| {
            request_frame(ctx);
            let time = frame_time(ctx);
            request_frame(ctx);
            time
        };
        let predicted = RawInput::default().predicted_dt;
        assert_eq!(frame(&ctx, 1.0, animate).0, predicted, "the first frame after a pause");
        assert!((frame(&ctx, 1.009, animate).0 - 0.009).abs() < 1e-5);
        assert!((frame(&ctx, 1.049, animate).0 - 0.04).abs() < 1e-5, "a slow frame moves the animation further");
        assert!((frame(&ctx, 1.06, frame_time).0 - 0.011).abs() < 1e-5);
        assert_eq!(frame(&ctx, 2.0, frame_time).0, predicted, "after the animation ended");
    }
}
