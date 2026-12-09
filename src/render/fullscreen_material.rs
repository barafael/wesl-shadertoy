//! Vendored and modified from Bevy 0.20's `bevy_core_pipeline::fullscreen_material`
//! (https://github.com/bevyengine/bevy, `crates/bevy_core_pipeline/src/fullscreen_material.rs`),
//! dual-licensed MIT OR Apache-2.0. Attribution: this file is a derivative of
//! that Bevy source file.
//!
//! Modifications for wesl-shadertoy:
//!
//! * The fragment shader is no longer fixed by `FullscreenMaterial::fragment_shader()`
//!   at plugin build time. Instead each extracted view may carry a
//!   [`ShaderToyFragment`] component naming the requested shader, and
//!   [`super::active`] decides per frame which shader is drawn and stores its
//!   pipeline in [`FullscreenMaterialPipelineId`]. This is what makes runtime
//!   shader hot-swapping possible (Bevy's stock material pipelines key their
//!   caches without the shader handle, so they cannot do this).
//! * `FullscreenMaterialPipeline` keeps one `Variants` cache per shader handle
//!   ([`FullscreenMaterialPipeline::main_pipeline`]); the app reuses a fixed
//!   set of handles, so pipelines are rebuilt in place, never accumulated.
//! * The bind group layout carries four extra `texture_2d` entries (bindings
//!   3..6) for shadertoy's buffer channels, and the bind group is rebuilt
//!   every frame instead of cached, because those channel views ping-pong
//!   per frame (see [`super::buffers`]).
//! * Two more entries (bindings 7 and 8) carry the rendered UI and a
//!   bilinear sampler for it (`i_ui`, see [`super::ui_pass`]). While that
//!   mode is on, [`fullscreen_material_system`] stands aside and the same
//!   pass is recorded after egui instead.
//! * Where the GPU runs compute ([`super::compute::GpuCompute`]), group 0 is
//!   also visible to compute passes and every pipeline gets a second group:
//!   the user's storage buffers ([`StorageLayout`], see [`super::compute`]).

use core::any::type_name;
use core::marker::PhantomData;

use bevy::app::{App, Plugin};
use bevy::asset::{AssetId, Handle};
use bevy::core_pipeline::{Core3d, Core3dSystems, FullscreenShader, tonemapping::tonemapping};
use bevy::ecs::component::Component;
use bevy::ecs::error::BevyError;
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::{IntoScheduleConfigs, ScheduleConfigs, ScheduleLabel};
use bevy::ecs::system::{BoxedSystem, Commands, Local, Res, SystemParam};
use bevy::math::UVec2;
use bevy::platform::collections::HashMap;
use bevy::render::diagnostic::RecordDiagnostics;
use bevy::render::extract_component::{
    ComponentUniforms, DynamicUniformIndex, ExtractComponent, ExtractComponentPlugin,
    UniformComponentPlugin,
};
use bevy::render::render_resource::binding_types::{
    sampler, storage_buffer_sized, texture_2d, uniform_buffer,
};
use bevy::render::render_resource::encase::internal::WriteInto;
use bevy::render::render_resource::{
    BindGroup, BindGroupEntries, BindGroupLayoutDescriptor, BindGroupLayoutEntries,
    BindingResource, Buffer, BufferDescriptor, BufferUsages, CachedRenderPipelineId, Canonical,
    ColorTargetState, ColorWrites, Extent3d, FragmentState, Operations, PipelineCache,
    RenderPassColorAttachment, RenderPassDescriptor, RenderPipeline, RenderPipelineDescriptor,
    Sampler, SamplerBindingType, SamplerDescriptor, ShaderStages, ShaderType, Specializer,
    SpecializerKey, TextureDescriptor, TextureDimension, TextureFormat, TextureSampleType,
    TextureUsages, TextureView, TextureViewDescriptor, Variants, VertexState,
};
use bevy::render::renderer::{RenderContext, RenderDevice, ViewQuery};
use bevy::render::view::ViewTarget;
use bevy::render::{RenderApp, RenderStartup};
use bevy::shader::Shader;

/// The shader the main world wants on screen, extracted onto the camera
/// entity. [`super::active`] switches to it once its pipelines are ready.
#[derive(Component, ExtractComponent, Clone, Debug, Default)]
#[extract_app(RenderApp)]
pub struct ShaderToyFragment {
    pub handle: Handle<Shader>,
    /// Bit per [`crate::compile::BUFFER_NAMES`] entry the shader defines.
    pub buffers: u8,
    /// Its compute passes and storage buffers.
    pub compute: crate::compile::Compute,
    /// Bumped by every successful compile (0 is the placeholder). Tells two
    /// compiles into the same handle apart, and keys resets on activation.
    pub generation: u32,
}

#[derive(Default)]
pub struct FullscreenMaterialPlugin<T: FullscreenMaterial> {
    _marker: PhantomData<T>,
}

impl<T: FullscreenMaterial> Plugin for FullscreenMaterialPlugin<T> {
    fn build(&self, app: &mut App) {
        app.add_plugins((
            ExtractComponentPlugin::<T>::default(),
            ExtractComponentPlugin::<ShaderToyFragment>::default(),
            UniformComponentPlugin::<T>::default(),
        ));

        let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
            return;
        };

        render_app.add_systems(RenderStartup, init_pipeline::<T>);

        let system = T::schedule_configs(fullscreen_material_system::<T>.into_configs());
        render_app.add_systems(T::schedule(), system);
    }
}

/// A trait to define a material that will render to the entire screen using a
/// fullscreen triangle.
///
/// (Modified from Bevy: the fragment shader comes from the per-view
/// [`ShaderToyFragment`] component instead of a static associated function.)
pub trait FullscreenMaterial:
    Component + ExtractComponent<RenderApp> + Clone + Copy + ShaderType + WriteInto + Default
{
    /// The schedule this effect runs in.
    ///
    /// Defaults to [`Core3d`] for 3D post-processing effects.
    fn schedule() -> impl ScheduleLabel + Clone {
        Core3d
    }

    /// Configures this effect's system set and system order.
    ///
    /// By default it's in [`Core3dSystems::PostProcess`] and before
    /// [`tonemapping`].
    fn schedule_configs(system: ScheduleConfigs<BoxedSystem>) -> ScheduleConfigs<BoxedSystem> {
        system
            .in_set(Core3dSystems::PostProcess)
            .before(tonemapping)
    }

    /// The fragment entry point to select when the shader module defines
    /// several (wesl-shadertoy addition: shadertoy shaders compile with the
    /// `fragment` entry plus one `fragment_buffer_*` per buffer pass).
    /// `None` lets wgpu pick the module's only entry point.
    fn fragment_entry_point() -> Option<&'static str> {
        None
    }

    /// Physical pixel rows at the top and bottom of the view that stay
    /// visible while [`super::CanvasCovered`] (wesl-shadertoy addition).
    fn overlay_rows(&self) -> [f32; 2] {
        [0.0, 0.0]
    }
}

/// The texture views bound at `@group(0) @binding(3..6)` as the shadertoy
/// buffer channels, plus the black 1×1 dummy used for channels the current
/// shader does not define (and as binding-0 filler for buffer passes).
///
/// (wesl-shadertoy addition: [`super::buffers::shadertoy_buffer_pass`]
/// republishes `views` every frame as the buffer passes produce results.)
#[derive(Resource)]
pub struct ChannelViews {
    pub views: [TextureView; 4],
    pub dummy: TextureView,
}

impl ChannelViews {
    /// Point every channel at the black dummy (no buffers defined).
    pub fn reset(&mut self) {
        self.views = std::array::from_fn(|_| self.dummy.clone());
    }
}

#[derive(Resource)]
pub struct FullscreenMaterialPipeline<T: FullscreenMaterial> {
    pub(crate) layout: BindGroupLayoutDescriptor,
    pub(crate) sampler: Sampler,
    /// Bound as `i_ui` whenever the rendered UI is not (transparent 1×1).
    pub(crate) ui_dummy: TextureView,
    /// `i_ui_sampler`: bilinear, clamp-to-edge.
    pub(crate) ui_sampler: Sampler,
    pub(crate) vertex: VertexState,
    /// Group 1, where the GPU runs compute passes.
    pub(crate) storage: Option<StorageLayout>,
    /// One specialization cache per fragment shader handle.
    variants:
        HashMap<AssetId<Shader>, Variants<RenderPipeline, FullscreenMaterialPipelineSpecializer>>,
    _marker: PhantomData<T>,
}

/// The storage group (`@group(1)`): four untyped read-write storage
/// buffers, whatever each shader declares there, so one layout serves every
/// shader and the slot handles' pipelines can be rebuilt in place.
pub(crate) struct StorageLayout {
    pub layout: BindGroupLayoutDescriptor,
    /// Bound to the slots a shader leaves empty, one per slot: WebGPU rejects
    /// a bind group that binds one buffer to two writable storage slots.
    pub dummies: [Buffer; 4],
}

impl<T: FullscreenMaterial> FullscreenMaterialPipeline<T> {
    /// The pipeline layout every shadertoy pipeline uses: group 0, plus the
    /// storage group where compute runs.
    pub(crate) fn layouts(&self) -> Vec<BindGroupLayoutDescriptor> {
        std::iter::once(self.layout.clone())
            .chain(self.storage.as_ref().map(|s| s.layout.clone()))
            .collect()
    }

    /// Group 0 for one pass: `source` at binding 0 (the dummy for passes
    /// without one), the uniforms, the four channels and `i_ui` (the
    /// transparent dummy for `None`).
    #[allow(clippy::too_many_arguments)] // one bind group, described in full
    pub(crate) fn bind_group(
        &self,
        device: &RenderDevice,
        cache: &PipelineCache,
        label: &str,
        source: &TextureView,
        uniforms: BindingResource,
        channels: [&TextureView; 4],
        ui: Option<&TextureView>,
    ) -> BindGroup {
        device.create_bind_group(
            label,
            &cache.get_bind_group_layout(&self.layout),
            &BindGroupEntries::sequential((
                source,
                &self.sampler,
                uniforms,
                channels[0],
                channels[1],
                channels[2],
                channels[3],
                ui.unwrap_or(&self.ui_dummy),
                &self.ui_sampler,
            )),
        )
    }

    /// The main-pass pipeline for `shader` rendering into `target_format`,
    /// queued on first request. Queuing again for the same handle and format
    /// returns the same id: when the handle's shader asset is replaced, Bevy
    /// rebuilds that pipeline in place.
    pub fn main_pipeline(
        &mut self,
        pipeline_cache: &PipelineCache,
        shader: &Handle<Shader>,
        target_format: TextureFormat,
    ) -> Result<CachedRenderPipelineId, BevyError> {
        // Called per view and per thumbnail every frame: build the layout
        // list only for a handle seen for the first time.
        if !self.variants.contains_key(&shader.id()) {
            let desc = RenderPipelineDescriptor {
                label: Some(format!("fullscreen_material_pipeline<{}>", type_name::<T>()).into()),
                layout: self.layouts(),
                vertex: self.vertex.clone(),
                fragment: Some(FragmentState {
                    shader: shader.clone(),
                    entry_point: T::fragment_entry_point().map(std::borrow::Cow::from),
                    targets: vec![Some(ColorTargetState {
                        format: TextureFormat::Rgba8UnormSrgb,
                        blend: None,
                        write_mask: ColorWrites::ALL,
                    })],
                    ..Default::default()
                }),
                ..Default::default()
            };
            self.variants.insert(
                shader.id(),
                Variants::new(FullscreenMaterialPipelineSpecializer, desc),
            );
        }
        let variants = self.variants.get_mut(&shader.id()).expect("inserted above");
        variants.specialize(
            pipeline_cache,
            FullscreenMaterialPipelineKey { target_format },
        )
    }
}

struct FullscreenMaterialPipelineSpecializer;

#[derive(PartialEq, Eq, Hash, Clone, Copy, SpecializerKey)]
struct FullscreenMaterialPipelineKey {
    target_format: TextureFormat,
}

impl Specializer<RenderPipeline> for FullscreenMaterialPipelineSpecializer {
    type Key = FullscreenMaterialPipelineKey;

    fn specialize(
        &self,
        key: Self::Key,
        descriptor: &mut RenderPipelineDescriptor,
    ) -> Result<Canonical<Self::Key>, BevyError> {
        let fragment = descriptor.fragment_mut()?;
        let color_target_state = ColorTargetState {
            format: key.target_format,
            blend: None,
            write_mask: ColorWrites::ALL,
        };
        fragment.set_target(0, color_target_state);
        Ok(key)
    }
}

fn init_pipeline<T: FullscreenMaterial>(
    mut commands: Commands,
    render_device: Res<RenderDevice>,
    fullscreen_shader: Res<FullscreenShader>,
    adapter: Res<bevy::render::renderer::RenderAdapter>,
) {
    let compute = super::compute::supported(&adapter, &render_device);
    commands.insert_resource(super::compute::GpuCompute(compute));
    let stages = if compute {
        ShaderStages::FRAGMENT | ShaderStages::COMPUTE
    } else {
        ShaderStages::FRAGMENT
    };
    let layout = BindGroupLayoutDescriptor::new(
        "fullscreen_material_bind_group_layout",
        &BindGroupLayoutEntries::sequential(
            stages,
            (
                texture_2d(TextureSampleType::Float { filterable: false }),
                // `i_sampler`. Non-filtering, so shaders may pair it with the
                // unfilterable channels below: a filtering binding passes naga
                // but makes wgpu reject the pipeline. The sampler itself is
                // `SamplerDescriptor::default()`, i.e. nearest.
                sampler(SamplerBindingType::NonFiltering),
                uniform_buffer::<T>(true),
                // shadertoy buffer channels A–D (i_channel_0()..i_channel_3()).
                // `Rgba32Float` views are unfilterable without the
                // `float32-filterable` feature, so the layout must not claim
                // otherwise; `textureLoad` works regardless.
                texture_2d(TextureSampleType::Float { filterable: false }),
                texture_2d(TextureSampleType::Float { filterable: false }),
                texture_2d(TextureSampleType::Float { filterable: false }),
                texture_2d(TextureSampleType::Float { filterable: false }),
                // `i_ui` and `i_ui_sampler`: the rendered UI (an 8-bit
                // colour target, so filterable) and a bilinear sampler.
                texture_2d(TextureSampleType::Float { filterable: true }),
                sampler(SamplerBindingType::Filtering),
            ),
        ),
    );
    let storage = compute.then(|| StorageLayout {
        layout: BindGroupLayoutDescriptor::new(
            "shadertoy_storage_layout",
            &BindGroupLayoutEntries::sequential(
                stages,
                (
                    storage_buffer_sized(false, None),
                    storage_buffer_sized(false, None),
                    storage_buffer_sized(false, None),
                    storage_buffer_sized(false, None),
                ),
            ),
        ),
        // Zeroed by wgpu; never written, since no shader declares the slot.
        dummies: std::array::from_fn(|i| {
            render_device.create_buffer(&BufferDescriptor {
                label: Some(&format!("shadertoy_storage_dummy_{i}")),
                size: 16,
                usage: BufferUsages::STORAGE,
                mapped_at_creation: false,
            })
        }),
    });
    let sampler = render_device.create_sampler(&SamplerDescriptor::default());
    let (ui_dummy, ui_sampler) = super::ui_pass::ui_bindings(&render_device);

    // Black 1×1 stand-in for channels the shader does not define. Textures
    // read as zero before anything is written, so a plain TEXTURE_BINDING
    // usage is enough; Rgba32Float keeps it format-compatible with buffers.
    let dummy = render_device.create_texture(&TextureDescriptor {
        label: Some("shadertoy_channel_dummy"),
        size: Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format: TextureFormat::Rgba32Float,
        usage: TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let dummy_view = dummy.create_view(&TextureViewDescriptor::default());
    commands.insert_resource(ChannelViews {
        views: std::array::from_fn(|_| dummy_view.clone()),
        dummy: dummy_view,
    });

    commands.insert_resource(FullscreenMaterialPipeline::<T> {
        layout,
        sampler,
        ui_dummy,
        ui_sampler,
        vertex: fullscreen_shader.to_vertex_state(),
        storage,
        variants: HashMap::default(),
        _marker: PhantomData,
    });
}

/// The main-pass pipeline of the shader currently drawn for a view, chosen
/// by [`super::active::activate_shader`].
#[derive(Component)]
pub struct FullscreenMaterialPipelineId<T: FullscreenMaterial>(
    pub CachedRenderPipelineId,
    PhantomData<T>,
);

impl<T: FullscreenMaterial> FullscreenMaterialPipelineId<T> {
    pub fn new(id: CachedRenderPipelineId) -> Self {
        Self(id, PhantomData)
    }
}

/// View query data for [`fullscreen_material_system`] (see [`PipelineViews`]
/// for why these queries are aliased).
type MaterialView<'w, 's, T> = ViewQuery<
    'w,
    's,
    (
        &'static ViewTarget,
        &'static DynamicUniformIndex<T>,
        &'static FullscreenMaterialPipelineId<T>,
        &'static T,
    ),
>;

/// What recording the main pass needs besides its view, shared by
/// [`fullscreen_material_system`] and [`super::ui_pass::ui_melt_pass`].
#[derive(SystemParam)]
pub struct MainPassParams<'w, T: FullscreenMaterial> {
    pipeline_cache: Res<'w, PipelineCache>,
    fullscreen_pipeline: Res<'w, FullscreenMaterialPipeline<T>>,
    render_device: Res<'w, RenderDevice>,
    data_uniforms: Res<'w, ComponentUniforms<T>>,
    channels: Res<'w, ChannelViews>,
    storage: Res<'w, super::compute::MainStorage>,
}

impl<T: FullscreenMaterial> MainPassParams<'_, T> {
    /// Whether `pipeline_id` is built, i.e. whether [`Self::draw`] would draw.
    pub fn ready(&self, pipeline_id: CachedRenderPipelineId) -> bool {
        self.pipeline_cache
            .get_render_pipeline(pipeline_id)
            .is_some()
    }

    /// Record the main pass of `pipeline_id` into `destination`, reading
    /// `source` at binding 0 and `ui` as `i_ui` (the transparent dummy for
    /// `None`). With `strips` (`[top, bottom]` rows of a `size` target), only
    /// those rows are shaded. Does nothing while the pipeline is still
    /// compiling.
    #[allow(clippy::too_many_arguments)] // one pass, described in full
    pub fn draw(
        &self,
        ctx: &mut RenderContext,
        label: &str,
        pipeline_id: CachedRenderPipelineId,
        settings_index: u32,
        source: &TextureView,
        ui: Option<&TextureView>,
        destination: &TextureView,
        strips: Option<([u32; 2], UVec2)>,
    ) {
        let Some(pipeline) = self.pipeline_cache.get_render_pipeline(pipeline_id) else {
            return;
        };
        let Some(settings_binding) = self.data_uniforms.uniforms().binding() else {
            return;
        };
        let fullscreen = &self.fullscreen_pipeline;
        // Where the layout has a storage group, it must be bound.
        let storage = self.storage.bind_group.as_ref();
        if fullscreen.storage.is_some() && storage.is_none() {
            return;
        }
        let bind_group = fullscreen.bind_group(
            &self.render_device,
            &self.pipeline_cache,
            "fullscreen_material_bind_group",
            source,
            settings_binding,
            self.channels.views.each_ref(),
            ui,
        );

        let pass_descriptor = RenderPassDescriptor {
            label: Some(label),
            color_attachments: &[Some(RenderPassColorAttachment {
                view: destination,
                depth_slice: None,
                resolve_target: None,
                ops: Operations::default(),
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        };

        let diagnostics = ctx.diagnostic_recorder();
        let diagnostics = diagnostics.as_deref();

        let mut render_pass = ctx.command_encoder().begin_render_pass(&pass_descriptor);
        let pass_span = diagnostics.pass_span(&mut render_pass, label.to_owned());

        render_pass.set_pipeline(pipeline);
        render_pass.set_bind_group(0, &bind_group, &[settings_index]);
        if let Some(storage) = storage {
            render_pass.set_bind_group(1, storage, &[]);
        }
        match strips {
            None => render_pass.draw(0..3, 0..1),
            Some(([top, bottom], size)) => {
                let (top, bottom) = (top.min(size.y), bottom.min(size.y));
                for (y, height) in [(0, top), (size.y - bottom, bottom)] {
                    if height > 0 && size.x > 0 {
                        render_pass.set_scissor_rect(0, y, size.x, height);
                        render_pass.draw(0..3, 0..1);
                    }
                }
            }
        }
        pass_span.end(&mut render_pass);
    }
}

/// (Modified from Bevy: instead of a cached [`FullscreenMaterialBindGroup`],
/// the bind group is created every frame so it always carries the current
/// [`ChannelViews`] — the buffer channels ping-pong each frame. While the
/// UI-texture mode is on, [`super::ui_pass::ui_melt_pass`] draws instead.)
pub fn fullscreen_material_system<'w, 's, T: FullscreenMaterial>(
    view: MaterialView<'w, 's, T>,
    p: MainPassParams<T>,
    ui_texture: Res<crate::ui_texture::UiTexture>,
    target: crate::debugger::MainPassTarget,
    covered: Res<super::CanvasCovered>,
    mut ctx: RenderContext,
    mut pass_label: Local<String>,
) {
    if ui_texture.on {
        return;
    }
    let (view_target, settings_index, pipeline_id, material) = view.into_inner();
    if !p.ready(pipeline_id.0) {
        return;
    }

    let post_process = view_target.post_process_write();
    // While the debugger is on, render into its offscreen image target;
    // `debugger_blit_pass` then draws it plus the overlay to the view.
    let destination = target.view(post_process.destination);
    // Under a covered canvas only the strips the glass blurs are shaded.
    let strips = covered.0.then(|| {
        let size = post_process.destination_texture.size();
        let size = target.size(UVec2::new(size.width, size.height));
        (material.overlay_rows().map(|r| r.ceil() as u32), size)
    });

    if pass_label.is_empty() {
        *pass_label = format!("fullscreen_material_pass<{}>", type_name::<T>());
    }
    p.draw(
        &mut ctx,
        &pass_label,
        pipeline_id.0,
        settings_index.index(),
        post_process.source,
        None,
        destination,
        strips,
    );
}
