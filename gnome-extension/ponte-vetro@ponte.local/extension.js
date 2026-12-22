// Sfoca lo schermo dietro la finestra di Ponte, e solo dietro quella.
import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import Meta from 'gi://Meta';
import Mtk from 'gi://Mtk';
import Shell from 'gi://Shell';
import St from 'gi://St';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

const BLUR_RADIUS = 60;
const CORNER_RADIUS = 28; // in punti: lo stesso raggio disegnato da Ponte
// Finché questo file esiste, Ponte sa che può usare il vetro più limpido.
const MARKER = GLib.build_filenamev([GLib.get_user_runtime_dir(), 'ponte-vetro']);

const isPonte = win =>
    win?.get_window_type() === Meta.WindowType.NORMAL &&
    win.get_wm_class()?.toLowerCase() === 'ponte';

// Contenitore che ritaglia la sfocatura con gli angoli tondi della finestra.
const RoundedClip = GObject.registerClass(
class PonteRoundedClip extends Clutter.Actor {
    vfunc_paint(context) {
        // Nelle miniature la posizione non è quella vera; alla fine delle
        // animazioni la finestra può essere più piccola di un pixel.
        const {width, height} = this.get_transformed_extents().size;
        if (this.is_in_clone_paint() || width < 2 || height < 2)
            return;
        const framebuffer = context.get_framebuffer();
        framebuffer.push_region_clip(this._region(framebuffer));
        super.vfunc_paint(context);
        framebuffer.pop_clip();
    }

    // Il ritaglio si esprime nei pixel dello schermo su cui si disegna.
    _region(framebuffer) {
        const view = global.stage.peek_stage_views()
            .find(v => v.get_framebuffer() === framebuffer);
        // Senza vista si sta fotografando l'intero schermo.
        const scale = view?.get_scale() ?? framebuffer.get_width() / global.stage.width;
        const layout = new Mtk.Rectangle();
        view?.get_layout(layout);
        const box = this.get_transformed_extents();
        const x = (box.origin.x - layout.x) * scale;
        const y = (box.origin.y - layout.y) * scale;
        const width = box.size.width * scale;
        const height = box.size.height * scale;
        const radius = Math.min((this.radius ?? 0) * scale, width / 2, height / 2);
        const region = Mtk.Region.create_rectangle(new Mtk.Rectangle({
            x: Math.round(x),
            y: Math.round(y + radius),
            width: Math.round(width),
            height: Math.max(0, Math.round(height - 2 * radius)),
        }));
        for (let row = 0; row < Math.ceil(radius); row++) {
            const dy = radius - row - 0.5;
            const inset = Math.ceil(radius - Math.sqrt(Math.max(0, radius * radius - dy * dy)));
            for (const top of [y + row, y + height - row - 1]) {
                region.union_rectangle(new Mtk.Rectangle({
                    x: Math.round(x + inset),
                    y: Math.round(top),
                    width: Math.max(0, Math.round(width - 2 * inset)),
                    height: 1,
                }));
            }
        }
        return region;
    }
});

export default class PonteVetro extends Extension {
    enable() {
        this._blurs = new Map(); // attore della finestra di Ponte -> sfocatura
        this._watched = new Set();
        global.display.connectObject('window-created', (_display, win) => {
            const actor = win.get_compositor_private();
            if (actor)
                this._watch(actor);
        }, this);
        for (const actor of global.get_window_actors())
            this._watch(actor);
        GLib.file_set_contents(MARKER, '');
    }

    disable() {
        GLib.unlink(MARKER);
        global.display.disconnectObject(this);
        for (const actor of [...this._watched])
            this._unwatch(actor);
        this._blurs = null;
        this._watched = null;
    }

    _watch(actor) {
        if (this._watched.has(actor))
            return;
        this._watched.add(actor);
        // Il risultato dipende da tutto ciò che sta sotto: quando cambia
        // qualcosa va ridisegnata l'intera sfocatura, non solo una porzione.
        const refresh = () => this._refresh(actor);
        actor.connectObject(
            'damaged', refresh,
            'notify::allocation', refresh,
            'notify::visible', refresh,
            'notify::opacity', refresh,
            'notify::scale-y', refresh,
            'destroy', () => this._unwatch(actor), this);
        const win = actor.meta_window;
        // Sotto XWayland la classe può arrivare dopo la creazione.
        win.connectObject(
            'notify::wm-class', () => this._attach(actor),
            'size-changed', () => this._layout(actor), this);
        this._attach(actor);
    }

    _unwatch(actor) {
        this._watched.delete(actor);
        actor.disconnectObject(this);
        actor.meta_window?.disconnectObject(this);
        this._blurs.get(actor)?.destroy();
        this._blurs.delete(actor);
    }

    _attach(actor) {
        if (this._blurs.has(actor) || !isPonte(actor.meta_window))
            return;
        const clip = new RoundedClip({name: 'ponte-vetro'});
        const pane = new Clutter.Actor();
        pane.add_constraint(new Clutter.BindConstraint({
            source: clip,
            coordinate: Clutter.BindCoordinate.SIZE,
        }));
        pane.add_effect(new Shell.BlurEffect({
            mode: Shell.BlurMode.BACKGROUND,
            radius: BLUR_RADIUS,
            brightness: 1.0,
        }));
        clip.add_child(pane);
        actor.insert_child_at_index(clip, 0);
        this._blurs.set(actor, clip);
        this._layout(actor);
    }

    _layout(actor) {
        const clip = this._blurs.get(actor);
        if (!clip)
            return;
        const win = actor.meta_window;
        const frame = win.get_frame_rect();
        const buffer = win.get_buffer_rect();
        clip.set_position(frame.x - buffer.x, frame.y - buffer.y);
        clip.set_size(frame.width, frame.height);
        const scale = St.ThemeContext.get_for_stage(global.stage).scale_factor;
        clip.radius = win.is_maximized() || win.is_fullscreen() ? 0 : CORNER_RADIUS * scale;
    }

    _refresh(actor) {
        for (const [ponte, clip] of this._blurs) {
            if (!ponte.visible)
                continue;
            if (actor === ponte ||
                actor.get_transformed_extents().intersection(ponte.get_transformed_extents())[0])
                clip.queue_redraw();
        }
    }
}
