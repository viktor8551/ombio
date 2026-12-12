use std::time::{Duration, Instant};

use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    keyboard::PhysicalKey,
    window::{WindowAttributes, WindowId},
};

use crate::{Context, Error, Filesystem, Game, Graphics};

// Target roughly 60 updates per second
const UPDATE_INTERVAL: Duration = Duration::from_secs(1).checked_div(60).unwrap();

fn next_update_deadline(current_deadline: Instant, finished_at: Instant) -> Instant {
    let elapsed = finished_at.duration_since(current_deadline);
    let elapsed_in_interval = elapsed.as_nanos() % UPDATE_INTERVAL.as_nanos();
    finished_at + (UPDATE_INTERVAL - Duration::from_nanos(elapsed_in_interval as u64))
}

pub(crate) fn run<G: Game>(
    event_loop: EventLoop<()>,
    window_attributes: WindowAttributes,
    filesystem: Filesystem,
    create_game: impl FnOnce(&Context) -> Result<G, Error>,
) -> Result<(), Error> {
    let mut application = Application {
        proxy: event_loop.create_proxy(),
        window_attributes,
        filesystem: Some(filesystem),
        create_game: Some(create_game),
        game: None,
        error: None,
        context: None,
        next_update: None,
    };
    let result = event_loop.run_app(&mut application);
    match application.error {
        Some(error) => Err(error),
        None => result.map_err(Error::Runtime),
    }
}

struct Application<G, F> {
    proxy: EventLoopProxy<()>,
    window_attributes: WindowAttributes,
    filesystem: Option<Filesystem>,
    create_game: Option<F>,
    game: Option<G>,
    error: Option<Error>,
    context: Option<Context>,
    next_update: Option<Instant>,
}

impl<G: Game, F> Application<G, F> {
    fn schedule_redraw(&mut self) {
        if self.error.is_none()
            && let Some(context) = &self.context
        {
            context.graphics().request_redraw();
        }
    }

    fn update_if_due(&mut self, now: Instant) -> bool {
        if self.error.is_some() || self.next_update.is_some_and(|deadline| now < deadline) {
            return false;
        }
        let Some(context) = &mut self.context else {
            return false;
        };
        let Some(game) = &mut self.game else {
            return false;
        };
        let current_deadline = self.next_update.unwrap_or(now);
        context.advance(now);
        game.update(context);
        context.input_mut().finish_update();
        self.next_update = Some(next_update_deadline(current_deadline, Instant::now()));
        true
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, error: Error) {
        self.error = Some(error);
        event_loop.exit();
    }
}

impl<G: Game, F: FnOnce(&Context) -> Result<G, Error>> ApplicationHandler for Application<G, F> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if event_loop.exiting() {
            return;
        }
        if self.context.is_some() || self.error.is_some() {
            self.schedule_redraw();
            return;
        }
        match event_loop.create_window(self.window_attributes.clone()) {
            Ok(window) => match pollster::block_on(Graphics::new(window, self.proxy.clone())) {
                Ok(graphics) => {
                    let filesystem = self
                        .filesystem
                        .take()
                        .expect("context is constructed only once");
                    let context = Context::new(graphics, filesystem);
                    let create_game = self
                        .create_game
                        .take()
                        .expect("game is constructed only once");
                    match create_game(&context) {
                        Ok(game) => {
                            self.game = Some(game);
                            self.context = Some(context);
                            self.schedule_redraw();
                        }
                        Err(error) => self.fail(event_loop, error),
                    }
                }
                Err(error) => self.fail(event_loop, error),
            },
            Err(error) => self.fail(event_loop, Error::WindowCreation(error)),
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if event_loop.exiting() {
            return;
        }
        if self.update_if_due(Instant::now()) {
            self.schedule_redraw();
        }
        event_loop.set_control_flow(match self.next_update {
            Some(deadline) if self.error.is_none() => ControlFlow::WaitUntil(deadline),
            _ => ControlFlow::Wait,
        });
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, _event: ()) {
        if let Some(context) = &self.context
            && let Err(error) = context.graphics().check_error()
        {
            self.fail(event_loop, error);
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self.error.is_some() {
            return;
        }
        let Some(context) = &mut self.context else {
            return;
        };
        if context.graphics().window_id() != window_id {
            return;
        }
        context.input_mut().handle_mouse_event(&event);
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(key) = event.physical_key {
                    context.input_mut().handle_key(key, event.state);
                }
            }
            WindowEvent::Focused(false) => context.input_mut().release_all(),
            WindowEvent::RedrawRequested => {
                if !context.graphics().can_render() {
                    return;
                }
                self.update_if_due(Instant::now());
                if let Some(context) = &mut self.context
                    && let Some(game) = &mut self.game
                    && let Err(error) = context.graphics_mut().render(game)
                {
                    self.fail(event_loop, error);
                }
            }
            WindowEvent::Occluded(occluded) => {
                context.graphics_mut().set_occluded(occluded);
                self.schedule_redraw();
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.schedule_redraw()
            }
            _ => {}
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if self.error.is_none()
            && let Some(context) = &self.context
            && let Err(error) = context.graphics().check_error()
        {
            self.error = Some(error);
        }
        self.game = None;
        self.context = None;
    }
}

#[cfg(test)]
mod tests {
    use super::{Duration, Instant, next_update_deadline};

    #[test]
    fn update_work_counts_toward_the_interval() {
        let started_at = Instant::now();
        let finished_at = started_at + Duration::from_millis(4);

        assert_eq!(
            next_update_deadline(started_at, finished_at) - started_at,
            Duration::from_nanos(16_666_666),
        );
    }
}
