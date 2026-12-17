use std::sync::Arc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{canvas, div, App, Context, Corners, ObjectFit, Pixels, RenderImage, Task, Window};

#[derive(IntoElement)]
pub(super) struct ChatGif {
    pub image: Arc<RenderImage>,
    pub corners: Corners<Pixels>,
}

// Như sticker trong chat: chạy một lượt khi hiện, ba lượt khi rê chuột vào.
const AUTOPLAY: usize = 1;
const REPLAY: usize = 3;

fn timeline(image: &RenderImage, loops: usize) -> impl Iterator<Item = (Duration, usize)> + use<> {
    let count = image.frame_count();
    let steps: Vec<_> = (0..count)
        .map(|i| {
            let delay = Duration::from(image.delay(i)).max(Duration::from_millis(45));
            (delay, (i + 1) % count)
        })
        .collect();
    steps.into_iter().cycle().take(count * loops)
}

struct Playback {
    frame: usize,
    // Thay lượt phát hoặc cuộn khỏi màn hình sẽ huỷ tác vụ cùng với trạng thái của ảnh.
    _task: Task<()>,
}

impl Playback {
    fn start(image: &RenderImage, loops: usize, cx: &mut Context<Self>) -> Self {
        let steps = timeline(image, loops);
        let task = cx.spawn(async move |this, cx| {
            for (delay, frame) in steps {
                cx.background_executor().timer(delay).await;
                if this
                    .update(cx, |state, cx| {
                        state.frame = frame;
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            frame: 0,
            _task: task,
        }
    }
}

impl RenderOnce for ChatGif {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self { image, corners } = self;
        let mut body = div().id("chat-gif").size_full();
        let mut frame = 0;
        if window.is_window_active() && !cx.reduce_motion() {
            // ID nằm trong phạm vi media-{seed} của từng tin, kể cả khi hai tin dùng chung ảnh.
            let playback = window.use_keyed_state(("gif-playback", image.id.0), cx, |_, cx| {
                Playback::start(&image, AUTOPLAY, cx)
            });
            frame = playback.read(cx).frame;
            let replay = image.clone();
            body = body.on_hover(move |hovered, _, cx| {
                if *hovered {
                    playback.update(cx, |state, cx| {
                        *state = Playback::start(&replay, REPLAY, cx);
                        cx.notify();
                    });
                }
            });
        }
        body.child(
            canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    let fit = ObjectFit::Cover.get_bounds(bounds, image.size(frame));
                    if let Err(err) = window.paint_image(bounds, fit, corners, image, frame, false)
                    {
                        tracing::warn!("Không vẽ được GIF: {err}");
                    }
                },
            )
            .size_full(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Delay, Frame, RgbaImage};

    #[test]
    fn chat_gif_stops_on_first_frame_and_replays_three_times() {
        let frames = [0, 70, 130].map(|ms| {
            Frame::from_parts(
                RgbaImage::new(1, 1),
                0,
                0,
                Delay::from_numer_denom_ms(ms, 1),
            )
        });
        let image = RenderImage::new(frames.to_vec());
        let steps = |loops| {
            timeline(&image, loops)
                .map(|(delay, frame)| (delay.as_millis(), frame))
                .collect::<Vec<_>>()
        };
        let cycle = [(45, 1), (70, 2), (130, 0)];
        assert_eq!(steps(AUTOPLAY), cycle);
        assert_eq!(steps(REPLAY), cycle.repeat(3));
    }
}
