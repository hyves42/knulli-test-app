use sdl2::event::Event;
use sdl2::pixels::Color;

fn main() -> Result<(), String> {
    let sdl = sdl2::init()?;
    let video = sdl.video()?;

    let window = video
        .window("SDL2 Test", 640, 480)
        .position_centered()
        .build()
        .map_err(|e| e.to_string())?;

    let mut canvas = window
        .into_canvas()
        .build()
        .map_err(|e| e.to_string())?;

    // Joysticks only deliver events once opened; keep them alive for the whole run.
    let joystick_subsystem = sdl.joystick()?;
    let count = joystick_subsystem.num_joysticks()?;
    let _joysticks: Vec<_> = (0..count)
        .filter_map(|i| joystick_subsystem.open(i).ok())
        .collect();

    let mut events = sdl.event_pump()?;

    'running: loop {
        for event in events.poll_iter() {
            match event {
                Event::Quit { .. }
                | Event::KeyDown { .. }
                | Event::JoyAxisMotion { .. }
                | Event::JoyBallMotion { .. }
                | Event::JoyHatMotion { .. }
                | Event::JoyButtonDown { .. }
                | Event::JoyButtonUp { .. } => break 'running,
                _ => {}
            }
        }

        canvas.set_draw_color(Color::RGB(255, 0, 0));
        canvas.clear();
        canvas.present();

        std::thread::sleep(std::time::Duration::from_millis(16));
    }

    Ok(())
}
