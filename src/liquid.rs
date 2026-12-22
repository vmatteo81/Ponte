//! Superfici traslucide condivise dal renderer Glow e dal ripiego a mesh.

use std::{
    f32::consts::FRAC_PI_2,
    sync::{Arc, OnceLock},
};

use eframe::{
    egui::{self, vec2, Color32, PaintCallbackInfo, Painter, Rect, Shape, Vec2},
    egui_glow::{CallbackFn, ShaderVersion},
    glow::{self, HasContext as _},
};

use crate::glass::palette;

// Attenua anche il testo nero sul desktop bianco dietro la lastra.
const PLAIN_ALPHA: f32 = 0.74;
const BLURRED_ALPHA: f32 = 0.44;

#[derive(Clone, Copy, Default)]
pub enum Backdrop {
    #[default]
    Plain,
    Blurred,
    /// Linux senza estensione: finestra bianca e opaca, tema chiaro.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    White,
}

/// Come si disegna una superficie nel tema chiaro.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Flat {
    Window,
    Card,
    Control,
    Primary,
    Track,
    Knob,
}

impl Backdrop {
    pub fn set(self, ctx: &egui::Context) {
        ctx.data_mut(|data| data.insert_temp(egui::Id::NULL, self));
    }

    pub fn get(ctx: &egui::Context) -> Self {
        ctx.data(|data| data.get_temp(egui::Id::NULL))
            .unwrap_or_default()
    }

    pub fn surface(self, maximized: bool) -> Surface {
        let (radius, alpha) = match self {
            Self::Plain | Self::White => (28.0, PLAIN_ALPHA),
            // Windows arrotonda da sé; su GNOME l'estensione usa lo stesso raggio.
            Self::Blurred => (if cfg!(windows) { 8.0 } else { 28.0 }, BLURRED_ALPHA),
        };
        let mut surface = Surface::new(if maximized { 0.0 } else { radius }, alpha);
        surface.flat = Flat::Window;
        surface
    }
}

fn renderer_id() -> egui::Id {
    static ID: OnceLock<egui::Id> = OnceLock::new();
    *ID.get_or_init(|| egui::Id::unique("programma del vetro liquido"))
}

#[derive(Clone, Copy)]
pub struct Surface {
    pub radius: f32,
    pub bevel: f32,
    pub tint: Color32,
    pub smoke: f32,
    pub glaze: f32,
    pub shine: f32,
    pub hover: f32,
    pub pressed: f32,
    pub flat: Flat,
}

impl Surface {
    pub fn new(radius: f32, smoke: f32) -> Self {
        Self {
            radius,
            bevel: 12.0,
            tint: Color32::WHITE,
            smoke,
            glaze: 0.0,
            shine: 1.0,
            hover: 0.0,
            pressed: 0.0,
            flat: Flat::Control,
        }
    }

    fn glaze_alpha(self) -> f32 {
        (self.glaze + 0.035 * self.hover - 0.04 * self.pressed).clamp(0.0, 1.0)
    }
}

pub fn install(ctx: &egui::Context, gl: Option<&glow::Context>) -> Option<Arc<Program>> {
    let result = gl
        .ok_or_else(|| "contesto Glow assente".to_owned())
        .and_then(Program::new);
    match result {
        Ok(program) => {
            let program = Arc::new(program);
            ctx.data_mut(|data| data.insert_temp(renderer_id(), program.clone()));
            Some(program)
        }
        Err(error) => {
            log::warn!("Vetro GLSL non disponibile, uso la mesh: {error}");
            None
        }
    }
}

pub fn shape(painter: &Painter, rect: Rect, mut surface: Surface) -> Shape {
    if !painter.is_visible() || !rect.is_positive() || !painter.clip_rect().intersects(rect) {
        return Shape::Noop;
    }

    surface.radius = surface.radius.min(rect.width().min(rect.height()) * 0.5);
    surface.bevel = surface.bevel.min(rect.width().min(rect.height()) * 0.46);
    if palette::is_light() {
        return flat(rect, surface);
    }
    let ctx = painter.ctx();
    let viewport = ctx.viewport_rect();
    let light = ctx
        .input(|i| i.pointer.hover_pos())
        .map_or(Vec2::ZERO, |p| {
            let offset = (p - viewport.center()) / viewport.size().max(Vec2::splat(1.0));
            offset.clamp(Vec2::splat(-0.5), Vec2::splat(0.5)) * 0.32
        });
    let light = (vec2(-0.72, -0.69) + light).normalized();
    let pixel = 1.0 / ctx.pixels_per_point();
    if let Some(program) = ctx.data(|data| data.get_temp::<Arc<Program>>(renderer_id())) {
        Shape::Callback(egui::PaintCallback {
            rect: rect.expand(pixel),
            callback: Arc::new(CallbackFn::new(move |info, painter| {
                program.paint(painter.gl(), info, rect, surface, light);
            })),
        })
    } else {
        mesh(rect, surface, light, pixel)
    }
}

/// Tema chiaro: niente vetro, solo riempimento e contorno.
fn flat(rect: Rect, surface: Surface) -> Shape {
    let ink = |alpha: f32| Color32::from_black_alpha((alpha * 255.0) as u8);
    let touch = 0.035 * surface.hover + 0.05 * surface.pressed;
    let radius = surface.radius.round() as u8;
    let (fill, border) = match surface.flat {
        Flat::Window => (palette::bg(), ink(0.16)),
        Flat::Card => (palette::well(), ink(0.08 + touch)),
        Flat::Control => (Color32::WHITE, ink(0.14 + 2.0 * touch)),
        Flat::Primary => (
            palette::accent().lerp_to_gamma(Color32::BLACK, 2.0 * touch),
            Color32::TRANSPARENT,
        ),
        Flat::Track => (surface.tint, ink(0.10)),
        Flat::Knob => (Color32::WHITE, ink(0.12)),
    };
    Shape::Rect(egui::epaint::RectShape::new(
        rect,
        radius,
        fill,
        egui::Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    ))
}

const FRAGMENT: &str = r#"
uniform vec2 center_px;
uniform vec2 half_size;
uniform vec2 light;
uniform vec4 geometry; // raggio, bisello, punti per pixel, intensità
uniform vec4 tint;     // RGB e velatura chiara
uniform vec3 state;    // fumé, hover, pressione

void main() {
    vec2 p = (gl_FragCoord.xy - center_px) * vec2(geometry.z, -geometry.z);
    float radius = geometry.x;
    vec2 q = abs(p) - half_size + vec2(radius);
    vec2 outer = max(q, vec2(0.0));
    float d = length(outer) + min(max(q.x, q.y), 0.0) - radius;
    float aa = geometry.z * 0.5;
    float coverage = 1.0 - smoothstep(-aa, aa, d);
    float depth = max(-d, 0.0);
    float edge = 1.0 - clamp(depth / geometry.y, 0.0, 1.0);

    // La normale del bisello ruota dalla faccia piatta al bordo verticale.
    vec2 axis = q.x > q.y ? vec2(1.0, 0.0) : vec2(0.0, 1.0);
    vec2 normal = (length(outer) > 0.0001 ? normalize(outer) : axis)
        * mix(vec2(-1.0), vec2(1.0), step(vec2(0.0), p));
    vec3 n = vec3(normal * edge, sqrt(max(1.0 - edge * edge, 0.0)));
    vec2 uv = clamp(p / half_size * 0.5 + 0.5, 0.0, 1.0);
    float a = pow(max(dot(normal, light), 0.0), 1.7) * (1.0 - 0.55 * (uv.x + uv.y) * 0.5);
    float b = pow(max(dot(normal, -light), 0.0), 2.2) * (0.45 + 0.55 * (uv.x + uv.y) * 0.5);
    float rim = 1.0 - smoothstep(0.45, 1.65, depth);
    float spec = pow(max(dot(n, vec3(light * 0.72, 0.694)), 0.0), 19.0) * a
        + 0.58 * pow(max(dot(n, vec3(-light * 0.72, 0.694)), 0.0), 19.0) * b;
    float highlight = clamp(geometry.w * (rim * (0.12 + 0.86 * a + 0.76 * b)
        + 0.23 * spec * edge + (0.075 * a + 0.05 * b) * edge * edge)
        * (1.0 + 0.20 * state.y - 0.22 * state.z), 0.0, 0.97);
    // Le caustiche sono luce nel bisello. La frangia resta sulla sola cresta.
    vec3 chrome = mix(vec3(1.0), vec3(0.79, 0.90, 1.0), rim * a * 0.40);
    chrome = mix(chrome, vec3(1.0, 0.91, 0.80), rim * b * 0.38);
    float glaze = clamp(tint.a + 0.035 * state.y - 0.04 * state.z, 0.0, 1.0);
    float shade = 0.10 * edge * edge * (1.0 - max(a, b));
    float smoke = state.x + (1.0 - state.x) * shade;
    vec4 base = vec4(tint.rgb * glaze, glaze + smoke * (1.0 - glaze));
    OUTPUT = (vec4(chrome * highlight, highlight) + base * (1.0 - highlight)) * coverage;
}
"#;

pub struct Program {
    program: glow::Program,
    buffer: glow::Buffer,
    vao: Option<glow::VertexArray>,
    center: Option<glow::UniformLocation>,
    half_size: Option<glow::UniformLocation>,
    light: Option<glow::UniformLocation>,
    geometry: Option<glow::UniformLocation>,
    tint: Option<glow::UniformLocation>,
    state: Option<glow::UniformLocation>,
}

impl Program {
    fn new(gl: &glow::Context) -> Result<Self, String> {
        let version = ShaderVersion::get(gl);
        let modern = version.is_new_shader_interface();
        let declaration = version.version_declaration();
        let attribute = if modern { "in" } else { "attribute" };
        let precision = if version.is_embedded() {
            "#ifdef GL_FRAGMENT_PRECISION_HIGH\nprecision highp float;\n#else\nprecision mediump float;\n#endif\n"
        } else {
            ""
        };
        let output = if modern {
            "out vec4 fragment;\n#define OUTPUT fragment\n"
        } else {
            "#define OUTPUT gl_FragColor\n"
        };
        let vertex = format!(
            "{declaration}{attribute} vec2 position;\nvoid main() {{ gl_Position = vec4(position, 0.0, 1.0); }}"
        );
        let fragment = format!("{declaration}{precision}{output}{FRAGMENT}");

        // Il contesto è corrente durante la creazione dell'app.
        unsafe {
            let program = gl.create_program()?;
            for (kind, source) in [
                (glow::VERTEX_SHADER, vertex),
                (glow::FRAGMENT_SHADER, fragment),
            ] {
                let shader = match gl.create_shader(kind) {
                    Ok(shader) => shader,
                    Err(error) => {
                        gl.delete_program(program);
                        return Err(error);
                    }
                };
                gl.shader_source(shader, &source);
                gl.compile_shader(shader);
                if !gl.get_shader_compile_status(shader) {
                    let error = gl.get_shader_info_log(shader);
                    gl.delete_shader(shader);
                    gl.delete_program(program);
                    return Err(error);
                }
                gl.attach_shader(program, shader);
                gl.delete_shader(shader);
            }
            gl.bind_attrib_location(program, 0, "position");
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                let error = gl.get_program_info_log(program);
                gl.delete_program(program);
                return Err(error);
            }
            let buffer = match gl.create_buffer() {
                Ok(buffer) => buffer,
                Err(error) => {
                    gl.delete_program(program);
                    return Err(error);
                }
            };
            let extensions = gl.supported_extensions();
            let vao = if gl.version().major >= 3
                || extensions.contains("GL_ARB_vertex_array_object")
                || extensions.contains("ARB_vertex_array_object")
                || extensions.contains("GL_OES_vertex_array_object")
                || extensions.contains("OES_vertex_array_object")
            {
                match gl.create_vertex_array() {
                    Ok(vao) => Some(vao),
                    Err(error) => {
                        gl.delete_buffer(buffer);
                        gl.delete_program(program);
                        return Err(error);
                    }
                }
            } else {
                None
            };
            let vertices = [-1.0_f32, -1.0, 3.0, -1.0, -1.0, 3.0];
            let bytes: Vec<_> = vertices.into_iter().flat_map(f32::to_ne_bytes).collect();
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(buffer));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, &bytes, glow::STATIC_DRAW);
            if let Some(vao) = vao {
                gl.bind_vertex_array(Some(vao));
                Self::bind_attribute(gl, buffer);
                gl.bind_vertex_array(None);
            }
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            Ok(Self {
                program,
                buffer,
                vao,
                center: gl.get_uniform_location(program, "center_px"),
                half_size: gl.get_uniform_location(program, "half_size"),
                light: gl.get_uniform_location(program, "light"),
                geometry: gl.get_uniform_location(program, "geometry"),
                tint: gl.get_uniform_location(program, "tint"),
                state: gl.get_uniform_location(program, "state"),
            })
        }
    }

    unsafe fn bind_attribute(gl: &glow::Context, buffer: glow::Buffer) {
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(buffer));
        gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 0, 0);
        gl.enable_vertex_attrib_array(0);
    }

    fn paint(
        &self,
        gl: &glow::Context,
        info: PaintCallbackInfo,
        rect: Rect,
        surface: Surface,
        light: Vec2,
    ) {
        let center = rect.center() * info.pixels_per_point;
        let [r, g, b, _] = rgb(surface.tint);
        // Glow ha già impostato viewport, scissor e blend premoltiplicato.
        unsafe {
            gl.use_program(Some(self.program));
            if let Some(vao) = self.vao {
                gl.bind_vertex_array(Some(vao));
            } else {
                Self::bind_attribute(gl, self.buffer);
            }
            gl.uniform_2_f32(
                self.center.as_ref(),
                center.x,
                info.screen_size_px[1] as f32 - center.y,
            );
            gl.uniform_2_f32(
                self.half_size.as_ref(),
                rect.width() * 0.5,
                rect.height() * 0.5,
            );
            gl.uniform_2_f32(self.light.as_ref(), light.x, light.y);
            gl.uniform_4_f32(
                self.geometry.as_ref(),
                surface.radius,
                surface.bevel,
                1.0 / info.pixels_per_point,
                surface.shine,
            );
            gl.uniform_4_f32(self.tint.as_ref(), r, g, b, surface.glaze);
            gl.uniform_3_f32(
                self.state.as_ref(),
                surface.smoke,
                surface.hover,
                surface.pressed,
            );
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            if self.vao.is_none() {
                gl.disable_vertex_attrib_array(0);
            }
        }
    }

    pub fn destroy(&self, gl: &glow::Context) {
        unsafe {
            if let Some(vao) = self.vao {
                gl.delete_vertex_array(vao);
            }
            gl.delete_buffer(self.buffer);
            gl.delete_program(self.program);
        }
    }
}

fn rgb(color: Color32) -> [f32; 4] {
    color
        .to_srgba_unmultiplied()
        .map(|value| f32::from(value) / 255.0)
}

fn mesh(rect: Rect, surface: Surface, light: Vec2, pixel: f32) -> Shape {
    const STEPS: u32 = 12;
    const STRAIGHT_STEPS: u32 = 6;
    const COUNT: u32 = 4 * (STEPS + STRAIGHT_STEPS);
    let mut mesh = egui::Mesh::default();
    let aa = pixel * 0.5;
    let bevel = surface.bevel;
    let mut depths = [
        bevel,
        bevel * 0.65,
        bevel * 0.37,
        bevel * 0.19,
        1.65,
        1.05,
        0.45,
        aa,
        -aa,
    ];
    depths
        .iter_mut()
        .for_each(|depth| *depth = depth.min(bevel));
    depths.sort_by(|a, b| b.total_cmp(a));
    mesh.colored_vertex(rect.center(), mesh_color(surface, 0.0, 0.0, 0.0, 0.0, 1.0));
    for (ring, depth) in depths.into_iter().enumerate() {
        let line = rect.shrink(depth);
        let radius = (surface.radius - depth).max(0.0);
        let corners = [
            line.right_top() + vec2(-radius, radius),
            line.right_bottom() + vec2(-radius, -radius),
            line.left_bottom() + vec2(radius, -radius),
            line.left_top() + vec2(radius, radius),
        ];
        for i in 0..COUNT {
            let corner = (i / (STEPS + STRAIGHT_STEPS)) as usize;
            let step = i % (STEPS + STRAIGHT_STEPS);
            let angle = (corner as f32 - 1.0 + step.min(STEPS) as f32 / STEPS as f32) * FRAC_PI_2;
            let normal = vec2(angle.cos(), angle.sin());
            let mut point = corners[corner] + normal * radius;
            if step > STEPS {
                point += (corners[(corner + 1) % 4] - corners[corner])
                    * ((step - STEPS) as f32 / STRAIGHT_STEPS as f32);
            }
            let uv = (point - rect.min) / rect.size();
            let diagonal = (uv.x.clamp(0.0, 1.0) + uv.y.clamp(0.0, 1.0)) * 0.5;
            let dot = normal.dot(light);
            let edge = 1.0 - (depth / bevel).clamp(0.0, 1.0);
            let rim = 1.0 - smoothstep(0.45, 1.65, depth);
            let coverage = smoothstep(-aa, aa, depth);
            mesh.colored_vertex(
                point,
                mesh_color(surface, edge, rim, dot, diagonal, coverage),
            );
        }
        let start = 1 + ring as u32 * COUNT;
        for i in 0..COUNT {
            let next = (i + 1) % COUNT;
            if ring == 0 {
                mesh.add_triangle(0, start + i, start + next);
            } else {
                mesh.add_triangle(start + i - COUNT, start + i, start + next - COUNT);
                mesh.add_triangle(start + next - COUNT, start + i, start + next);
            }
        }
    }
    Shape::mesh(mesh)
}

fn smoothstep(min: f32, max: f32, value: f32) -> f32 {
    let t = ((value - min) / (max - min)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

// Agli anelli della mesh applichiamo la stessa illuminazione del frammento GLSL.
fn mesh_color(s: Surface, edge: f32, rim: f32, dot: f32, diagonal: f32, coverage: f32) -> Color32 {
    let a = dot.max(0.0).powf(1.7) * (1.0 - 0.55 * diagonal);
    let b = (-dot).max(0.0).powf(2.2) * (0.45 + 0.55 * diagonal);
    let z = (1.0 - edge * edge).sqrt() * 0.694;
    let lateral = dot * edge * 0.72;
    let spec = (z + lateral).max(0.0).powi(19) * a + 0.58 * (z - lateral).max(0.0).powi(19) * b;
    let light = (s.shine
        * (rim * (0.12 + 0.86 * a + 0.76 * b)
            + 0.23 * spec * edge
            + (0.075 * a + 0.05 * b) * edge * edge)
        * (1.0 + 0.20 * s.hover - 0.22 * s.pressed))
        .clamp(0.0, 0.97);
    let glaze = s.glaze_alpha();
    let smoke = s.smoke + (1.0 - s.smoke) * 0.10 * edge * edge * (1.0 - a.max(b));
    let chrome = [
        1.0 - 0.21 * rim * a * 0.40,
        1.0 - 0.10 * rim * a * 0.40 - 0.09 * rim * b * 0.38,
        1.0 - 0.20 * rim * b * 0.38,
    ];
    let [r, g, b, _] = rgb(s.tint);
    let channel = |tint: f32, chrome: f32| {
        ((tint * glaze * (1.0 - light) + chrome * light) * coverage * 255.0_f32).round() as u8
    };
    let alpha = (light + (glaze + smoke * (1.0 - glaze)) * (1.0 - light)) * coverage;
    Color32::from_rgba_premultiplied(
        channel(r, chrome[0]),
        channel(g, chrome[1]),
        channel(b, chrome[2]),
        (alpha * 255.0).round() as u8,
    )
}
