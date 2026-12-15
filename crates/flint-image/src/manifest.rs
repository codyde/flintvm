use serde::{Deserialize, Serialize};

use crate::{
    config::{ImageConfig, OciImageConfig},
    error::{Error, Result},
};

/// On-disk image metadata version. Bumped when the injected guest bits change
/// incompatibly (v2 adds /etc/flint exec defaults and the version marker).
pub const SCHEMA_VERSION: u32 = 3;

pub const MEDIA_OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub const MEDIA_OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub const MEDIA_DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
pub const MEDIA_DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
pub const MEDIA_OCI_CONFIG: &str = "application/vnd.oci.image.config.v1+json";
pub const MEDIA_DOCKER_CONFIG: &str = "application/vnd.docker.container.image.v1+json";

pub const MANIFEST_ACCEPT: &str = concat!(
    "application/vnd.oci.image.index.v1+json,",
    "application/vnd.docker.distribution.manifest.list.v2+json,",
    "application/vnd.oci.image.manifest.v1+json,",
    "application/vnd.docker.distribution.manifest.v2+json,",
    "application/vnd.docker.distribution.manifest.v1+prettyjws;q=0.5"
);

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Platform {
    #[serde(default)]
    pub architecture: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub variant: Option<String>,
}

impl Platform {
    pub fn is_linux_arm64(&self) -> bool {
        self.os == "linux" && self.architecture == "arm64"
    }

    /// v8 is the baseline 64-bit ARM userspace we boot on Apple silicon.
    /// Accept a missing variant and reject v9+/other variants.
    pub fn is_v8(&self) -> bool {
        matches!(self.variant.as_deref(), None | Some("") | Some("v8"))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
    #[serde(default)]
    pub media_type: String,
    pub digest: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<Platform>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub urls: Option<Vec<String>>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct ImageIndex {
    #[serde(default)]
    pub manifests: Vec<Descriptor>,
}

#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code)]
pub(crate) struct ImageManifest {
    #[serde(default)]
    pub media_type: Option<String>,
    pub config: Descriptor,
    #[serde(default)]
    pub layers: Vec<Descriptor>,
}

/// One layer as recorded in image metadata.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LayerInfo {
    pub digest: String,
    pub size: u64,
    pub media_type: String,
}

impl From<&Descriptor> for LayerInfo {
    fn from(d: &Descriptor) -> Self {
        LayerInfo {
            digest: d.digest.clone(),
            size: d.size,
            media_type: d.media_type.clone(),
        }
    }
}

/// Result of resolving a reference: everything known before downloading blobs.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ResolvedImage {
    pub reference: String,
    pub manifest_digest: String,
    pub config_digest: String,
    pub layers: Vec<Descriptor>,
    pub config: ImageConfig,
    pub architecture: String,
    pub os: String,
    pub variant: Option<String>,
}

impl ResolvedImage {
    pub(crate) fn from_parts(
        reference: String,
        manifest_digest: String,
        config_digest: String,
        manifest: ImageManifest,
        oci: OciImageConfig,
    ) -> Result<Self> {
        if oci.architecture.as_deref() != Some("arm64") {
            return Err(Error::NoArm64Variant {
                reference: reference.clone(),
                available: oci.architecture.clone().unwrap_or_else(|| "unknown".into()),
            });
        }
        if let Some(os) = oci.os.as_deref()
            && os != "linux"
        {
            return Err(Error::NoArm64Variant {
                reference: reference.clone(),
                available: format!("{os}/{}", oci.architecture.as_deref().unwrap_or("arm64")),
            });
        }
        Ok(ResolvedImage {
            reference,
            manifest_digest,
            config_digest,
            layers: manifest.layers,
            config: oci.clone().into_image_config(),
            architecture: oci.architecture.unwrap_or_else(|| "arm64".into()),
            os: oci.os.unwrap_or_else(|| "linux".into()),
            variant: oci.variant,
        })
    }

    pub fn total_layer_bytes(&self) -> u64 {
        self.layers.iter().map(|l| l.size).sum()
    }
}

/// Timing breakdown, recorded so `flintvm pull` can report real numbers.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Timings {
    pub resolve_ms: u64,
    pub download_ms: u64,
    pub flatten_ms: u64,
    pub extract_ms: u64,
    pub mke2fs_ms: u64,
    pub fixup_ms: u64,
    pub total_ms: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AgentInfo {
    pub dest: String,
    pub sha256: String,
    pub size: u64,
}

/// On-disk metadata stored next to `rootfs.ext4`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ImageMeta {
    pub schema: u32,
    /// Canonical reference (`docker.io/library/python:3.12-slim`).
    pub reference: String,
    /// Reference as the user typed it.
    pub requested: String,
    /// Resolved manifest digest (`sha256:...`).
    pub digest: String,
    pub config_digest: String,
    pub architecture: String,
    pub os: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    /// Unix seconds when this disk was built.
    pub created_at: u64,
    /// Sum of regular file contents in the flattened rootfs.
    pub content_bytes: u64,
    /// Sparse ext4 image size in bytes.
    pub disk_bytes: u64,
    /// Blocks actually allocated on the host (sparse images are mostly holes).
    #[serde(default)]
    pub disk_alloc_bytes: u64,
    /// Root disk filename inside the image directory (usually `rootfs.ext4`).
    pub disk: String,
    /// Flattened tar filename inside the image directory, if kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tar: Option<String>,
    pub config: ImageConfig,
    pub layers: Vec<LayerInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentInfo>,
    #[serde(default)]
    pub timings: Timings,
}

impl ImageMeta {
    pub fn layers_total_bytes(&self) -> u64 {
        self.layers.iter().map(|l| l.size).sum()
    }
}
