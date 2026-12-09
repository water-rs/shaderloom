use std::borrow::Cow;

/// Re-export used by generated shader layout expressions.
pub use wgpu;

/// One shader entry point and its backend-specific name or binary.
#[derive(Debug, Clone, Copy)]
pub struct CompiledEntryPoint {
    /// Original WGSL entry-point name.
    pub name: &'static str,
    /// Shader stage.
    pub stage: ShaderStage,
    /// Name emitted by Naga's Metal backend.
    pub metal_name: &'static str,
    /// Compute workgroup size. Non-compute entry points use zeroes.
    pub workgroup_size: (u32, u32, u32),
    /// Metal threadgroup allocation sizes, in argument order.
    pub workgroup_memory_sizes: &'static [u32],
    /// Stage-specific DXIL bytecode.
    pub dxil: Option<&'static [u8]>,
}

/// Shader stage independent from backend-specific wgpu types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShaderStage {
    /// Vertex entry point.
    Vertex,
    /// Fragment entry point.
    Fragment,
    /// Compute entry point.
    Compute,
}

/// Returns the device features needed to load native shader artifacts.
///
/// GLES does not advertise passthrough shaders, so the intersection is empty
/// and the validated WGSL path remains active for that backend.
#[must_use]
pub fn required_features(adapter_features: wgpu::Features) -> wgpu::Features {
    adapter_features & wgpu::Features::PASSTHROUGH_SHADERS
}

/// One reflected bind group used both for offline translation and runtime layout creation.
#[derive(Debug, Clone, Copy)]
pub struct ReflectedBindGroup {
    /// Entries in binding-number order.
    pub entries: &'static [wgpu::BindGroupLayoutEntry],
}

/// A WGSL module with target-native artifacts produced by Shaderloom's build-script API.
#[derive(Debug, Clone, Copy)]
pub struct CompiledShader {
    label: &'static str,
    wgsl: Option<&'static str>,
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "android")),
        expect(dead_code, reason = "only Linux and Android targets select SPIR-V")
    )]
    spirv: Option<&'static [u32]>,
    #[cfg_attr(
        not(target_vendor = "apple"),
        expect(dead_code, reason = "only Apple targets select MetalLib")
    )]
    metallib: Option<&'static [u8]>,
    entry_points: &'static [CompiledEntryPoint],
    bind_groups: &'static [ReflectedBindGroup],
}

impl CompiledShader {
    /// Creates an embedded shader from generated build artifacts.
    #[must_use]
    pub const fn new(
        label: &'static str,
        wgsl: Option<&'static str>,
        spirv: Option<&'static [u32]>,
        metallib: Option<&'static [u8]>,
        entry_points: &'static [CompiledEntryPoint],
        bind_groups: &'static [ReflectedBindGroup],
    ) -> Self {
        Self {
            label,
            wgsl,
            spirv,
            metallib,
            entry_points,
            bind_groups,
        }
    }

    /// Creates the shader module for one entry point.
    ///
    /// Native Metal, Vulkan, and Direct3D 12 devices receive offline-compiled
    /// artifacts. GLES and WebGPU receive the build-validated WGSL module because
    /// their public wgpu backends do not accept a portable offline binary.
    ///
    /// # Panics
    ///
    /// Panics when the entry point is absent, a native artifact is missing, or a
    /// native device was created without `PASSTHROUGH_SHADERS`.
    #[must_use]
    pub fn create_entry_point(
        &self,
        device: &wgpu::Device,
        stage: ShaderStage,
        name: &str,
    ) -> CompiledShaderModule {
        let entry_point = self.entry_point(stage, name);

        match backend(device) {
            #[cfg(all(
                not(target_arch = "wasm32"),
                not(target_vendor = "apple"),
                feature = "gles"
            ))]
            Backend::Gles => CompiledShaderModule {
                module: create_dynamic_wgsl_module(
                    device,
                    Some(self.label),
                    self.wgsl
                        .expect("WGSL artifact is required for this backend"),
                ),
                entry_point: entry_point.name,
            },
            #[cfg(target_arch = "wasm32")]
            Backend::WebGpu => CompiledShaderModule {
                module: create_dynamic_wgsl_module(
                    device,
                    Some(self.label),
                    self.wgsl
                        .expect("WGSL artifact is required for this backend"),
                ),
                entry_point: entry_point.name,
            },
            #[cfg(target_vendor = "apple")]
            Backend::Metal => self.create_metal_entry_point(device, entry_point),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            Backend::Vulkan => {
                require_passthrough(device, self.label);
                let spirv = self
                    .spirv
                    .unwrap_or_else(|| panic!("shader '{}' has no embedded SPIR-V", self.label));
                CompiledShaderModule {
                    module: create_passthrough_module(
                        device,
                        wgpu::ShaderModuleDescriptorPassthrough {
                            label: Some(self.label),
                            entry_points: passthrough_entry_points(std::iter::once((
                                entry_point.name,
                                entry_point,
                            ))),
                            spirv: Some(Cow::Borrowed(spirv)),
                            ..Default::default()
                        },
                    ),
                    entry_point: entry_point.name,
                }
            }
            #[cfg(target_os = "windows")]
            Backend::Dx12 => {
                require_passthrough(device, self.label);
                let dxil = entry_point.dxil.unwrap_or_else(|| {
                    panic!(
                        "shader '{}' entry point '{}' has no embedded DXIL",
                        self.label, entry_point.name
                    )
                });
                CompiledShaderModule {
                    module: create_passthrough_module(
                        device,
                        wgpu::ShaderModuleDescriptorPassthrough {
                            label: Some(self.label),
                            // wgpu validates that a DXIL module declares exactly
                            // one entry point.
                            entry_points: passthrough_entry_points(std::iter::once((
                                entry_point.name,
                                entry_point,
                            ))),
                            dxil: Some(Cow::Borrowed(dxil)),
                            ..Default::default()
                        },
                    ),
                    entry_point: entry_point.name,
                }
            }
        }
    }

    #[cfg(target_vendor = "apple")]
    fn create_metal_entry_point(
        &self,
        device: &wgpu::Device,
        entry_point: &CompiledEntryPoint,
    ) -> CompiledShaderModule {
        if !entry_point.workgroup_memory_sizes.is_empty() {
            // Upstream wgpu 31.0.1 Metal passthrough omits threadgroup-memory sizes
            // for `var<workgroup>` compute shaders (gfx-rs/wgpu#10673 / #10800).
            let source = self.wgsl.unwrap_or_else(|| {
                panic!(
                    "shader '{}' entry point '{}' uses var<workgroup> and requires \
                     embedded WGSL on Metal until gfx-rs/wgpu#10800 ships",
                    self.label, entry_point.name
                )
            });
            // SAFETY: the WGSL source was validated at build time when this
            // `CompiledShader` was generated.
            let module = unsafe {
                device.create_shader_module_trusted(
                    wgpu::ShaderModuleDescriptor {
                        label: Some(self.label),
                        source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(source)),
                    },
                    wgpu::ShaderRuntimeChecks::unchecked(),
                )
            };
            return CompiledShaderModule {
                module,
                entry_point: entry_point.name,
            };
        }
        require_passthrough(device, self.label);
        let metallib = self
            .metallib
            .unwrap_or_else(|| panic!("shader '{}' has no embedded MetalLib", self.label));
        CompiledShaderModule {
            module: create_passthrough_module(
                device,
                wgpu::ShaderModuleDescriptorPassthrough {
                    label: Some(self.label),
                    entry_points: passthrough_entry_points(std::iter::once((
                        entry_point.metal_name,
                        entry_point,
                    ))),
                    metallib: Some(Cow::Borrowed(metallib)),
                    ..Default::default()
                },
            ),
            entry_point: entry_point.metal_name,
        }
    }

    /// Creates vertex and fragment modules for one render pipeline.
    ///
    /// Backends whose native artifact can contain multiple entry points load
    /// that artifact once and share the resulting module between both stages.
    /// Direct3D 12 uses one stage-specific DXIL module per entry point.
    ///
    /// # Panics
    ///
    /// Panics under the same conditions as [`Self::create_entry_point`].
    #[must_use]
    pub fn create_render_stages(
        &self,
        device: &wgpu::Device,
        vertex_name: &str,
        fragment_name: &str,
    ) -> (CompiledShaderModule, CompiledShaderModule) {
        let (vertex, mut fragments) =
            self.create_render_entry_points(device, vertex_name, &[fragment_name]);
        let fragment = fragments
            .pop()
            .expect("one fragment entry point was requested");
        (vertex, fragment)
    }

    /// Creates one vertex module and any number of fragment modules.
    ///
    /// Metal, Vulkan, GLES, and WebGPU load the multi-entry artifact once and
    /// share the resulting module. Direct3D 12 loads the stage-specific DXIL
    /// artifact for each requested entry point.
    ///
    /// # Panics
    ///
    /// Panics under the same conditions as [`Self::create_entry_point`].
    #[must_use]
    pub fn create_render_entry_points(
        &self,
        device: &wgpu::Device,
        vertex_name: &str,
        fragment_names: &[&str],
    ) -> (CompiledShaderModule, Vec<CompiledShaderModule>) {
        let vertex = self.entry_point(ShaderStage::Vertex, vertex_name);
        let fragments = fragment_names
            .iter()
            .map(|name| self.entry_point(ShaderStage::Fragment, name))
            .collect::<Vec<_>>();

        match backend(device) {
            #[cfg(all(
                not(target_arch = "wasm32"),
                not(target_vendor = "apple"),
                feature = "gles"
            ))]
            Backend::Gles => shared_render_entry_points(
                create_dynamic_wgsl_module(
                    device,
                    Some(self.label),
                    self.wgsl
                        .expect("WGSL artifact is required for this backend"),
                ),
                vertex.name,
                fragments.iter().map(|entry| entry.name),
            ),
            #[cfg(target_arch = "wasm32")]
            Backend::WebGpu => shared_render_entry_points(
                create_dynamic_wgsl_module(
                    device,
                    Some(self.label),
                    self.wgsl
                        .expect("WGSL artifact is required for this backend"),
                ),
                vertex.name,
                fragments.iter().map(|entry| entry.name),
            ),
            #[cfg(target_vendor = "apple")]
            Backend::Metal => {
                require_passthrough(device, self.label);
                let metallib = self
                    .metallib
                    .unwrap_or_else(|| panic!("shader '{}' has no embedded MetalLib", self.label));
                let module = create_passthrough_module(
                    device,
                    wgpu::ShaderModuleDescriptorPassthrough {
                        label: Some(self.label),
                        entry_points: passthrough_entry_points(
                            std::iter::once((vertex.metal_name, vertex))
                                .chain(fragments.iter().map(|entry| (entry.metal_name, *entry))),
                        ),
                        metallib: Some(Cow::Borrowed(metallib)),
                        ..Default::default()
                    },
                );
                shared_render_entry_points(
                    module,
                    vertex.metal_name,
                    fragments.iter().map(|entry| entry.metal_name),
                )
            }
            #[cfg(any(target_os = "linux", target_os = "android"))]
            Backend::Vulkan => {
                require_passthrough(device, self.label);
                let spirv = self
                    .spirv
                    .unwrap_or_else(|| panic!("shader '{}' has no embedded SPIR-V", self.label));
                let module = create_passthrough_module(
                    device,
                    wgpu::ShaderModuleDescriptorPassthrough {
                        label: Some(self.label),
                        entry_points: passthrough_entry_points(
                            std::iter::once((vertex.name, vertex))
                                .chain(fragments.iter().map(|entry| (entry.name, *entry))),
                        ),
                        spirv: Some(Cow::Borrowed(spirv)),
                        ..Default::default()
                    },
                );
                shared_render_entry_points(
                    module,
                    vertex.name,
                    fragments.iter().map(|entry| entry.name),
                )
            }
            #[cfg(target_os = "windows")]
            Backend::Dx12 => {
                let vertex = self.create_entry_point(device, ShaderStage::Vertex, vertex_name);
                let fragments = fragment_names
                    .iter()
                    .map(|name| self.create_entry_point(device, ShaderStage::Fragment, name))
                    .collect();
                (vertex, fragments)
            }
        }
    }

    /// Creates bind group layouts matching the bindings used for native AOT translation.
    #[must_use]
    pub fn create_bind_group_layouts(&self, device: &wgpu::Device) -> Vec<wgpu::BindGroupLayout> {
        self.bind_groups
            .iter()
            .enumerate()
            .map(|(index, group)| {
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some(&format!("{} bind group {index}", self.label)),
                    entries: group.entries,
                })
            })
            .collect()
    }

    /// Returns compact WGSL when source delivery is enabled for this target.
    #[must_use]
    pub const fn wgsl(&self) -> Option<&'static str> {
        self.wgsl
    }

    fn entry_point(&self, stage: ShaderStage, name: &str) -> &CompiledEntryPoint {
        self.entry_points
            .iter()
            .find(|entry| entry.stage == stage && entry.name == name)
            .unwrap_or_else(|| {
                panic!(
                    "shader '{}' has no {stage:?} entry point named '{name}'",
                    self.label
                )
            })
    }
}

/// One wgpu shader module paired with the backend-specific entry-point name.
#[derive(Debug)]
pub struct CompiledShaderModule {
    module: wgpu::ShaderModule,
    entry_point: &'static str,
}

impl CompiledShaderModule {
    /// Returns the wgpu module.
    #[must_use]
    pub const fn module(&self) -> &wgpu::ShaderModule {
        &self.module
    }

    /// Returns the entry-point name used by the selected backend artifact.
    #[must_use]
    pub const fn entry_point(&self) -> &'static str {
        self.entry_point
    }
}

fn shared_render_entry_points(
    module: wgpu::ShaderModule,
    vertex_entry_point: &'static str,
    fragment_entry_points: impl IntoIterator<Item = &'static str>,
) -> (CompiledShaderModule, Vec<CompiledShaderModule>) {
    let fragments = fragment_entry_points
        .into_iter()
        .map(|entry_point| CompiledShaderModule {
            module: module.clone(),
            entry_point,
        })
        .collect();
    (
        CompiledShaderModule {
            module,
            entry_point: vertex_entry_point,
        },
        fragments,
    )
}

/// Creates a WGSL shader module for a shader that is genuinely dynamic at runtime.
#[must_use]
pub fn create_dynamic_wgsl_module(
    device: &wgpu::Device,
    label: Option<&str>,
    source: &str,
) -> wgpu::ShaderModule {
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label,
        source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(source)),
    })
}

/// Memoizes runtime-compiled WGSL modules for one device.
///
/// Runtime-assembled shaders (fused filter chains, specialized spatial
/// passes, user fragment surfaces) are compiled from a fully substituted
/// source string, so that string *is* the specialization key: two callers
/// that produce byte-identical WGSL must share one [`wgpu::ShaderModule`].
///
/// One cache belongs to one device. Sharing a cache across devices would hand
/// out modules the other device cannot use, so hosts own a cache next to the
/// device they created it for.
///
/// The map is behind a `Mutex` because this is pure memoization with no
/// cross-thread protocol to model as a channel: lookups happen during
/// pipeline setup, and a hit costs one hash of the source.
#[derive(Default)]
pub struct WgslModuleCache {
    modules: std::sync::Mutex<std::collections::HashMap<String, wgpu::ShaderModule>>,
}

impl core::fmt::Debug for WgslModuleCache {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("WgslModuleCache")
            .finish_non_exhaustive()
    }
}

impl WgslModuleCache {
    /// Creates an empty cache for one device.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the module compiled from `source`, compiling it on first use.
    ///
    /// # Panics
    ///
    /// Panics when a previous caller panicked while holding the cache lock.
    #[must_use]
    pub fn module(
        &self,
        device: &wgpu::Device,
        label: Option<&str>,
        source: &str,
    ) -> wgpu::ShaderModule {
        let mut modules = self
            .modules
            .lock()
            .expect("WGSL module cache poisoned by a panicking compile");
        if let Some(module) = modules.get(source) {
            return module.clone();
        }
        let module = create_dynamic_wgsl_module(device, label, source);
        modules.insert(source.to_owned(), module.clone());
        module
    }

    /// Number of distinct sources compiled through this cache.
    ///
    /// # Panics
    ///
    /// Panics when a previous caller panicked while holding the cache lock.
    #[must_use]
    pub fn len(&self) -> usize {
        self.modules
            .lock()
            .expect("WGSL module cache poisoned by a panicking compile")
            .len()
    }

    /// Whether this cache has compiled anything yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn require_passthrough(device: &wgpu::Device, label: &str) {
    assert!(
        device
            .features()
            .contains(wgpu::Features::PASSTHROUGH_SHADERS),
        "native shader '{label}' requires a device created with PASSTHROUGH_SHADERS"
    );
}

/// Builds the entry-point table a passthrough descriptor declares for the
/// artifact it loads: the backend-facing name of every entry point the caller
/// will use, with its workgroup size (zeroed on non-compute stages).
///
/// wgpu validates a pipeline's entry point against this list, and the Metal
/// backend takes the compute grid size from it, keyed by the same name the
/// pipeline passes — the translated Metal name, not the WGSL one.
#[cfg(not(target_arch = "wasm32"))]
fn passthrough_entry_points<'a>(
    entry_points: impl IntoIterator<Item = (&'static str, &'a CompiledEntryPoint)>,
) -> Cow<'static, [wgpu::PassthroughShaderEntryPoint<'static>]> {
    Cow::Owned(
        entry_points
            .into_iter()
            .map(|(name, entry)| wgpu::PassthroughShaderEntryPoint {
                name: Cow::Borrowed(name),
                workgroup_size: entry.workgroup_size,
            })
            .collect(),
    )
}

#[cfg(not(target_arch = "wasm32"))]
fn create_passthrough_module(
    device: &wgpu::Device,
    descriptor: wgpu::ShaderModuleDescriptorPassthrough<'_>,
) -> wgpu::ShaderModule {
    // SAFETY: Every binary is generated from the validated WGSL module together
    // with the reflected bind-group layout embedded in the same CompiledShader.
    unsafe { device.create_shader_module_passthrough(descriptor) }
}

#[derive(Debug, Clone, Copy)]
enum Backend {
    #[cfg(target_os = "windows")]
    Dx12,
    #[cfg(all(
        not(target_arch = "wasm32"),
        not(target_vendor = "apple"),
        feature = "gles"
    ))]
    Gles,
    #[cfg(target_vendor = "apple")]
    Metal,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    Vulkan,
    #[cfg(target_arch = "wasm32")]
    WebGpu,
}

#[cfg(target_arch = "wasm32")]
const fn backend(_device: &wgpu::Device) -> Backend {
    Backend::WebGpu
}

#[cfg(not(target_arch = "wasm32"))]
fn backend(device: &wgpu::Device) -> Backend {
    #[cfg(target_vendor = "apple")]
    // SAFETY: `as_hal` only exposes the handle when the device really is that backend,
    // and this only reads whether it matched — the handle never escapes.
    if unsafe { device.as_hal::<wgpu::hal::api::Metal>() }.is_some() {
        return Backend::Metal;
    }

    #[cfg(target_os = "windows")]
    // SAFETY: as above — a backend probe whose handle never escapes.
    if unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }.is_some() {
        return Backend::Dx12;
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    // SAFETY: as above — a backend probe whose handle never escapes.
    if unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }.is_some() {
        return Backend::Vulkan;
    }

    #[cfg(all(not(target_vendor = "apple"), feature = "gles"))]
    // SAFETY: as above — a backend probe whose handle never escapes.
    if unsafe { device.as_hal::<wgpu::hal::api::Gles>() }.is_some() {
        return Backend::Gles;
    }

    panic!("shaderloom embedded shaders do not support this wgpu backend")
}

/// Includes a generated SPIR-V artifact on Linux and Android, the targets that
/// select Vulkan.
#[macro_export]
macro_rules! include_compiled_spirv {
    ($file:literal) => {{
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            Some(wgpu::include_spirv_source!(concat!(
                env!("OUT_DIR"),
                "/",
                $file
            )))
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            None
        }
    }};
}

/// Includes a checked-in SPIR-V artifact — relative to the crate's manifest
/// dir — on Linux and Android, the targets that select Vulkan.
#[macro_export]
macro_rules! include_packaged_spirv {
    ($file:literal) => {{
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            Some(wgpu::include_spirv_source!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/",
                $file
            )))
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            None
        }
    }};
}

/// Includes a generated `MetalLib` artifact on Apple targets.
#[macro_export]
macro_rules! include_compiled_metallib {
    ($file:literal) => {{
        #[cfg(target_vendor = "apple")]
        {
            Some(include_bytes!(concat!(env!("OUT_DIR"), "/", $file)).as_slice())
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            None
        }
    }};
}

/// Includes generated DXIL for one entry point on Windows.
#[macro_export]
macro_rules! include_compiled_dxil {
    ($file:literal) => {{
        #[cfg(target_os = "windows")]
        {
            Some(include_bytes!(concat!(env!("OUT_DIR"), "/", $file)).as_slice())
        }
        #[cfg(not(target_os = "windows"))]
        {
            None
        }
    }};
}

/// Includes WGSL only when a selected backend consumes source shaders.
#[cfg(any(feature = "gles", target_arch = "wasm32"))]
#[macro_export]
macro_rules! include_wgsl_source {
    ($source:expr) => {
        Some($source)
    };
}

/// Omits WGSL from native builds that only load compiled shader artifacts.
#[cfg(not(any(feature = "gles", target_arch = "wasm32")))]
#[macro_export]
macro_rules! include_wgsl_source {
    ($source:expr) => {
        None
    };
}

/// Includes WGSL for shaders that declare `var<workgroup>`, including on Apple
/// targets where crates.io wgpu 31.0.1 Metal passthrough omits threadgroup-memory
/// sizes (gfx-rs/wgpu#10673 / #10800).
#[cfg(any(feature = "gles", target_arch = "wasm32", target_vendor = "apple"))]
#[macro_export]
macro_rules! include_workgroup_wgsl_source {
    ($source:expr) => {
        Some($source)
    };
}

/// Omits WGSL for `var<workgroup>` shaders on targets whose passthrough backend
/// handles workgroup memory natively.
#[cfg(not(any(feature = "gles", target_arch = "wasm32", target_vendor = "apple")))]
#[macro_export]
macro_rules! include_workgroup_wgsl_source {
    ($source:expr) => {
        None
    };
}
