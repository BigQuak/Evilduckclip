//! Short-lived on-screen message in the top-right corner (port of edcui/toast.c).
use gtk::prelude::*;
use std::cell::Cell;
use std::f64::consts::PI;
use std::rc::Rc;
use std::time::Instant;

fn rrect(cr: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -PI / 2.0, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, PI / 2.0);
    cr.arc(x + r, y + h - r, r, PI / 2.0, PI);
    cr.arc(x + r, y + r, r, PI, 3.0 * PI / 2.0);
    cr.close_path();
}

pub fn run(kind: &str, text: &str) -> i32 {
    std::env::set_var("GDK_BACKEND", "x11");
    std::env::set_var("GTK_CSD", "0");
    if gtk::init().is_err() {
        return 2;
    }
    let err = kind == "err" || kind == "error";
    let (pad, icon) = (18i32, 30i32);
    let win = gtk::Window::new(gtk::WindowType::Popup);
    win.set_type_hint(gtk::gdk::WindowTypeHint::Notification);
    win.set_keep_above(true);
    win.set_skip_taskbar_hint(true);
    win.set_accept_focus(false);
    win.set_app_paintable(true);
    if let Some(vis) = gtk::prelude::GtkWindowExt::screen(&win).and_then(|s| s.rgba_visual()) {
        win.set_visual(Some(&vis));
    }
    let font = gtk::pango::FontDescription::from_string("Sans Bold 13");
    let ly = win.create_pango_layout(Some(text));
    ly.set_font_description(Some(&font));
    let (tw, th) = ly.pixel_size();
    let w = 5 + pad * 2 + icon + tw + pad + 4;
    let h = icon.max(th) + pad * 2;
    win.set_size_request(w, h);
    win.set_default_size(w, h);
    let mut wa = gtk::gdk::Rectangle::new(0, 0, 1920, 1080);
    if let Some(d) = gtk::gdk::Display::default() {
        if let Some(m) = d.primary_monitor().or_else(|| d.monitor(0)) {
            wa = m.workarea();
        }
    }
    win.move_(wa.x() + wa.width() - w - 24, wa.y() + 24);
    let text_s = text.to_string();
    win.connect_draw(move |wd, cr| {
        let (wf, hf) = (w as f64, h as f64);
        cr.set_operator(gtk::cairo::Operator::Clear);
        let _ = cr.paint();
        cr.set_operator(gtk::cairo::Operator::Over);
        rrect(cr, 0.5, 0.5, wf - 1.0, hf - 1.0, 14.0);
        cr.set_source_rgba(0.06, 0.035, 0.04, 0.96);
        let _ = cr.fill_preserve();
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.10);
        cr.set_line_width(1.0);
        let _ = cr.stroke();
        let _ = cr.save();
        rrect(cr, 0.5, 0.5, wf - 1.0, hf - 1.0, 14.0);
        cr.clip();
        if err {
            cr.set_source_rgb(0.95, 0.65, 0.15)
        } else {
            cr.set_source_rgb(0.91, 0.14, 0.17)
        }
        cr.rectangle(0.0, 0.0, 5.0, hf);
        let _ = cr.fill();
        let _ = cr.restore();
        let cx = 5.0 + pad as f64 + icon as f64 / 2.0;
        let cy = hf / 2.0;
        let r = icon as f64 / 2.0 - 2.0;
        cr.set_source_rgb(1.0, 1.0, 1.0);
        cr.set_line_width(3.0);
        cr.arc(cx, cy, r, 0.35, 2.2);
        let _ = cr.stroke();
        cr.arc(cx, cy, r, 3.5, 5.35);
        let _ = cr.stroke();
        cr.arc(cx, cy, icon as f64 / 5.0, 0.0, 2.0 * PI);
        let _ = cr.fill();
        let ly = wd.create_pango_layout(Some(&text_s));
        let f = gtk::pango::FontDescription::from_string("Sans Bold 13");
        ly.set_font_description(Some(&f));
        let (_, th) = ly.pixel_size();
        cr.move_to((5 + pad * 2 + icon) as f64, (hf - th as f64) / 2.0);
        pangocairo::functions::show_layout(cr, &ly);
        glib::Propagation::Stop
    });
    win.realize();
    if let Some(gw) = win.window() {
        gw.input_shape_combine_region(&gtk::cairo::Region::create(), 0, 0);
    }
    win.set_opacity(0.0);
    win.show();
    let born = Instant::now();
    let done = Rc::new(Cell::new(false));
    let wc = win.clone();
    glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
        let age = born.elapsed().as_secs_f64() * 1000.0;
        let (life, fade) = (3600.0, 400.0);
        if age >= life {
            gtk::main_quit();
            return glib::ControlFlow::Break;
        }
        let o = if age < 150.0 {
            age / 150.0
        } else if age > life - fade {
            (life - age) / fade
        } else {
            1.0
        };
        wc.set_opacity(o.clamp(0.0, 1.0));
        glib::ControlFlow::Continue
    });
    let _ = done;
    gtk::main();
    0
}
