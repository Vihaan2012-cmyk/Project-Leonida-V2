//! What a registered descriptor means to Vulkan: the image view a T# asks for and the sampler an S# asks for.

use ash::vk;

use super::format::{FORMATS, Format, Kind, format};
use super::gfx10::{
    self, AddressMode, Border, Compare, Image, ImageType, MipFilter, Reduction, SELECT_ONE,
    SELECT_W, SELECT_X, SELECT_ZERO, Sampler, Swizzle,
};

/// The Vulkan view of a texture a T# describes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewInfo {
    pub view_type: vk::ImageViewType,
    pub format: vk::Format,
    pub base_mip: u32,
    pub mips: u32,
    pub base_layer: u32,
    pub layers: u32,
    pub components: [vk::ComponentSwizzle; 4],
    pub min_lod: f32,
    pub samples: u32,
}

/// Which format a view of a resource in `resource` takes when its T# names `code`: the resource's own when the
/// codes agree, else the format of that code in the resource's channel order (an sRGB view of a UNORM image),
/// else the first of that code. Depth and stencil formats are only viewed as themselves.
pub fn view_format(resource: &Format, code: u32) -> Option<&'static Format> {
    if resource.gfx10 == code && !resource.typeless {
        return format(resource.dxgi);
    }
    if resource.kind != Kind::Color {
        return FORMATS
            .iter()
            .find(|f| f.kind == resource.kind && f.gfx10 == code && f.vulkan == resource.vulkan)
            .or_else(|| plane_view(resource, code));
    }
    let candidates = || {
        FORMATS
            .iter()
            .filter(move |f| f.gfx10 == code && f.kind == Kind::Color && !f.typeless)
    };
    candidates()
        .find(|f| f.channels == resource.channels)
        .or_else(|| candidates().next())
}

/// The plane of a depth texture a T# of a colour format reads, as the title samples them: `8_UINT` the stencil,
/// `32_FLOAT` or `16_UNORM` the depth (measured: its deferred passes read a 32-bit depth with stencil through
/// both).
fn plane_view(resource: &Format, code: u32) -> Option<&'static Format> {
    const STENCIL_8_UINT: u32 = 5;
    const DEPTH_16_UNORM: u32 = 7;
    const DEPTH_32_FLOAT: u32 = 22;
    let plane = |kind: Kind| {
        FORMATS
            .iter()
            .find(|f| f.kind == kind && f.vulkan == resource.vulkan)
    };
    match (code, resource.kind) {
        (STENCIL_8_UINT, Kind::DepthStencil | Kind::StencilPlane) => plane(Kind::StencilPlane),
        (DEPTH_16_UNORM | DEPTH_32_FLOAT, Kind::DepthStencil) => plane(Kind::DepthPlane),
        (DEPTH_16_UNORM | DEPTH_32_FLOAT, Kind::Depth | Kind::DepthPlane) => format(resource.dxgi),
        _ => None,
    }
}

/// `DST_SEL` as a component mapping: the hardware's channels X to W are the view format's red to alpha as its
/// channel order says, and a channel the format lacks reads as zero. An alpha-only format is stored in a
/// one-channel Vulkan format, whose red holds the hardware's X (the glyph atlas of the title's text is one).
pub fn components(swizzle: Swizzle, view: &Format) -> [vk::ComponentSwizzle; 4] {
    let channels = if view.dxgi == super::format::dxgi::A8_UNORM {
        [SELECT_X, SELECT_ZERO, SELECT_ZERO, SELECT_ONE]
    } else {
        view.channels
    };
    swizzle.map(|select| {
        if select == SELECT_ONE {
            return vk::ComponentSwizzle::ONE;
        }
        if (SELECT_X..=SELECT_W).contains(&select)
            && let Some(i) = channels.iter().position(|c| *c == select)
        {
            return [
                vk::ComponentSwizzle::R,
                vk::ComponentSwizzle::G,
                vk::ComponentSwizzle::B,
                vk::ComponentSwizzle::A,
            ][i];
        }
        vk::ComponentSwizzle::ZERO
    })
}

/// The view type shaders sample a T# of this type through: a cube is a six-layer 2D array there, because the
/// shader has already chosen the face.
pub fn view_type(ty: ImageType) -> vk::ImageViewType {
    match ty {
        ImageType::D1 => vk::ImageViewType::TYPE_1D,
        ImageType::D1Array => vk::ImageViewType::TYPE_1D_ARRAY,
        ImageType::D3 => vk::ImageViewType::TYPE_3D,
        ImageType::Cube | ImageType::D2Array | ImageType::D2MsaaArray => {
            vk::ImageViewType::TYPE_2D_ARRAY
        }
        ImageType::D2 | ImageType::D2Msaa => vk::ImageViewType::TYPE_2D,
    }
}

/// `None` when no format has the code the T# names, or the resource cannot be viewed as it.
pub fn view_info(image: &Image, resource: &Format) -> Option<ViewInfo> {
    let view = view_format(resource, image.format)?;
    Some(ViewInfo {
        view_type: view_type(image.ty),
        format: view.vulkan,
        base_mip: image.first_mip,
        mips: image.mip_count,
        base_layer: image.first_layer,
        layers: if image.ty == ImageType::D3 {
            1
        } else {
            image.layer_count
        },
        components: components(image.swizzle, view),
        min_lod: image.min_lod,
        samples: image.samples,
    })
}

/// The group of block-compressed formats a view may switch within (UNORM and sRGB, signed and unsigned).
fn compressed_class(format: vk::Format) -> Option<u32> {
    use vk::Format as F;
    Some(match format {
        F::BC1_RGB_UNORM_BLOCK | F::BC1_RGB_SRGB_BLOCK => 1,
        F::BC1_RGBA_UNORM_BLOCK | F::BC1_RGBA_SRGB_BLOCK => 2,
        F::BC2_UNORM_BLOCK | F::BC2_SRGB_BLOCK => 3,
        F::BC3_UNORM_BLOCK | F::BC3_SRGB_BLOCK => 4,
        F::BC4_UNORM_BLOCK | F::BC4_SNORM_BLOCK => 5,
        F::BC5_UNORM_BLOCK | F::BC5_SNORM_BLOCK => 6,
        F::BC6H_UFLOAT_BLOCK | F::BC6H_SFLOAT_BLOCK => 7,
        F::BC7_UNORM_BLOCK | F::BC7_SRGB_BLOCK => 8,
        _ => return None,
    })
}

/// Whether a view of format `view` is allowed on an image of format `image` made with `mutable_format`.
fn view_fits(view: vk::Format, image: vk::Format, mutable_format: bool) -> bool {
    if view == image {
        return true;
    }
    if !mutable_format {
        return false;
    }
    if compressed_class(image).is_some() || compressed_class(view).is_some() {
        return compressed_class(image) == compressed_class(view);
    }
    let size = |f: vk::Format| {
        FORMATS
            .iter()
            .find(|c| c.vulkan == f && c.kind == Kind::Color)
            .map(|c| (c.block, c.bytes))
    };
    matches!((size(view), size(image)), (Some(a), Some(b)) if a == b)
}

/// Brings a view a descriptor asked for inside the image it landed on: a descriptor can name an address another
/// texture has since taken, with more mips than it has or another format class. The range is cut to the image and
/// a format the image cannot be viewed as becomes its own.
pub fn fit_view(
    info: &mut ViewInfo,
    image_format: vk::Format,
    mutable_format: bool,
    mips: u32,
    layers: u32,
) {
    info.base_mip = info.base_mip.min(mips.saturating_sub(1));
    info.mips = info.mips.min(mips - info.base_mip).max(1);
    info.base_layer = info.base_layer.min(layers.saturating_sub(1));
    info.layers = info.layers.min(layers - info.base_layer).max(1);
    if !view_fits(info.format, image_format, mutable_format) {
        info.format = image_format;
    }
}

/// The sampler an S# asks for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SamplerParams {
    pub mag: vk::Filter,
    pub min: vk::Filter,
    pub mipmap: vk::SamplerMipmapMode,
    pub address: [vk::SamplerAddressMode; 3],
    pub lod_bias: f32,
    pub anisotropy: Option<f32>,
    pub compare: Option<vk::CompareOp>,
    pub min_lod: f32,
    pub max_lod: f32,
    pub border: vk::BorderColor,
    /// The index into the border colour table when the colour is custom.
    pub custom_border: Option<u32>,
    pub reduction: vk::SamplerReductionMode,
    pub unnormalized: bool,
}

fn address_mode(mode: AddressMode) -> vk::SamplerAddressMode {
    match mode {
        AddressMode::Wrap => vk::SamplerAddressMode::REPEAT,
        AddressMode::Mirror => vk::SamplerAddressMode::MIRRORED_REPEAT,
        AddressMode::ClampBorder => vk::SamplerAddressMode::CLAMP_TO_BORDER,
        AddressMode::MirrorOnceLastTexel
        | AddressMode::MirrorOnceHalfBorder
        | AddressMode::MirrorOnceBorder => vk::SamplerAddressMode::MIRROR_CLAMP_TO_EDGE,
        AddressMode::ClampLastTexel | AddressMode::ClampHalfBorder => {
            vk::SamplerAddressMode::CLAMP_TO_EDGE
        }
    }
}

fn compare_op(compare: Compare) -> vk::CompareOp {
    vk::CompareOp::from_raw(compare as i32)
}

/// As the hardware reads the S#, with what Vulkan requires of an unnormalised sampler applied (no mips, no
/// anisotropy, no comparison, clamped addressing) and a sampler without a mip filter held to the base level.
pub fn sampler_params(s: &Sampler, max_bias: f32) -> SamplerParams {
    let filter = |f: gfx10::Filter| {
        if f.linear() {
            vk::Filter::LINEAR
        } else {
            vk::Filter::NEAREST
        }
    };
    let mut p = SamplerParams {
        mag: filter(s.mag),
        min: filter(s.min),
        mipmap: if s.mip == MipFilter::Linear {
            vk::SamplerMipmapMode::LINEAR
        } else {
            vk::SamplerMipmapMode::NEAREST
        },
        address: [s.address_u, s.address_v, s.address_w].map(address_mode),
        lod_bias: s.lod_bias.clamp(-max_bias, max_bias),
        anisotropy: (s.max_anisotropy > 1).then_some(s.max_anisotropy as f32),
        compare: (s.compare_never || s.compare != Compare::Never).then(|| compare_op(s.compare)),
        min_lod: s.min_lod,
        max_lod: s.max_lod,
        border: match (s.border, s.integer_border) {
            (Border::OpaqueBlack, false) => vk::BorderColor::FLOAT_OPAQUE_BLACK,
            (Border::OpaqueBlack, true) => vk::BorderColor::INT_OPAQUE_BLACK,
            (Border::OpaqueWhite, false) => vk::BorderColor::FLOAT_OPAQUE_WHITE,
            (Border::OpaqueWhite, true) => vk::BorderColor::INT_OPAQUE_WHITE,
            (_, false) => vk::BorderColor::FLOAT_TRANSPARENT_BLACK,
            (_, true) => vk::BorderColor::INT_TRANSPARENT_BLACK,
        },
        custom_border: (s.border == Border::Table).then_some(s.border_index),
        reduction: match s.reduction {
            Reduction::Minimum => vk::SamplerReductionMode::MIN,
            Reduction::Maximum => vk::SamplerReductionMode::MAX,
            _ => vk::SamplerReductionMode::WEIGHTED_AVERAGE,
        },
        unnormalized: s.unnormalized,
    };
    if s.mip == MipFilter::None {
        p.min_lod = 0.0;
        p.max_lod = 0.25;
    }
    if s.unnormalized {
        let edge = |m: vk::SamplerAddressMode| {
            if m == vk::SamplerAddressMode::CLAMP_TO_BORDER {
                m
            } else {
                vk::SamplerAddressMode::CLAMP_TO_EDGE
            }
        };
        p.address = [edge(p.address[0]), edge(p.address[1]), p.address[2]];
        p.min = p.mag;
        p.mipmap = vk::SamplerMipmapMode::NEAREST;
        p.min_lod = 0.0;
        p.max_lod = 0.0;
        p.anisotropy = None;
        p.compare = None;
    }
    p
}

impl SamplerParams {
    /// The create info; chain `SamplerReductionModeCreateInfo` for a reduction other than weighted average, and
    /// a custom border colour for `custom_border`.
    pub fn create_info(&self) -> vk::SamplerCreateInfo<'static> {
        vk::SamplerCreateInfo::default()
            .mag_filter(self.mag)
            .min_filter(self.min)
            .mipmap_mode(self.mipmap)
            .address_mode_u(self.address[0])
            .address_mode_v(self.address[1])
            .address_mode_w(self.address[2])
            .mip_lod_bias(self.lod_bias)
            .anisotropy_enable(self.anisotropy.is_some())
            .max_anisotropy(self.anisotropy.unwrap_or(1.0))
            .compare_enable(self.compare.is_some())
            .compare_op(self.compare.unwrap_or(vk::CompareOp::NEVER))
            .min_lod(self.min_lod)
            .max_lod(self.max_lod)
            .border_color(self.border)
            .unnormalized_coordinates(self.unnormalized)
    }
}

#[cfg(test)]
mod fit_tests {
    use super::*;

    fn info(format: vk::Format, base_mip: u32, mips: u32) -> ViewInfo {
        ViewInfo {
            view_type: vk::ImageViewType::TYPE_2D,
            format,
            base_mip,
            mips,
            base_layer: 0,
            layers: 1,
            components: [vk::ComponentSwizzle::IDENTITY; 4],
            min_lod: 0.0,
            samples: 1,
        }
    }

    #[test]
    fn a_view_with_more_mips_than_the_image_is_cut_to_it() {
        let mut v = info(vk::Format::R8_UNORM, 0, 8);
        fit_view(&mut v, vk::Format::R8_UNORM, false, 1, 1);
        assert_eq!((v.base_mip, v.mips), (0, 1));
        let mut v = info(vk::Format::R8_UNORM, 5, 3);
        fit_view(&mut v, vk::Format::R8_UNORM, false, 4, 1);
        assert_eq!((v.base_mip, v.mips), (3, 1));
        let mut v = info(vk::Format::R8_UNORM, 1, 2);
        fit_view(&mut v, vk::Format::R8_UNORM, false, 6, 1);
        assert_eq!((v.base_mip, v.mips), (1, 2));
    }

    #[test]
    fn layers_are_cut_to_the_image() {
        let mut v = info(vk::Format::R8_UNORM, 0, 1);
        v.layers = 6;
        fit_view(&mut v, vk::Format::R8_UNORM, false, 1, 2);
        assert_eq!((v.base_layer, v.layers), (0, 2));
    }

    #[test]
    fn a_block_format_over_an_uncompressed_image_becomes_the_image_format() {
        let mut v = info(vk::Format::BC7_UNORM_BLOCK, 0, 1);
        fit_view(&mut v, vk::Format::R8_UNORM, true, 1, 1);
        assert_eq!(v.format, vk::Format::R8_UNORM);
    }

    #[test]
    fn another_format_of_the_class_needs_a_mutable_image() {
        let srgb = vk::Format::R8G8B8A8_SRGB;
        let mut v = info(vk::Format::R8G8B8A8_UNORM, 0, 1);
        fit_view(&mut v, srgb, false, 1, 1);
        assert_eq!(v.format, srgb);
        let mut v = info(vk::Format::R8G8B8A8_UNORM, 0, 1);
        fit_view(&mut v, srgb, true, 1, 1);
        assert_eq!(v.format, vk::Format::R8G8B8A8_UNORM);
    }

    #[test]
    fn block_formats_switch_only_within_their_class() {
        assert!(view_fits(
            vk::Format::BC7_UNORM_BLOCK,
            vk::Format::BC7_SRGB_BLOCK,
            true
        ));
        assert!(!view_fits(
            vk::Format::BC3_UNORM_BLOCK,
            vk::Format::BC7_UNORM_BLOCK,
            true
        ));
        assert!(view_fits(
            vk::Format::R32_UINT,
            vk::Format::E5B9G9R9_UFLOAT_PACK32,
            true
        ));
        assert!(!view_fits(
            vk::Format::R16_UNORM,
            vk::Format::R32_UINT,
            true
        ));
    }
}
