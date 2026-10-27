/*
 * Copyright 2026-present ScyllaDB
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

//! This crate provides functionality for e2etest tests to manage running services in chroot
//! environment based on container images.

use nix::errno::Errno;
use nix::fcntl;
use nix::fcntl::Flock;
use nix::fcntl::FlockArg;
use nix::fcntl::OFlag;
use nix::mount;
use nix::mount::MsFlags;
use nix::sched;
use nix::sys::stat::Mode;
use nix::unistd;
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::File;
use std::fs::Permissions;
use std::io;
use std::iter;
use std::mem;
use std::ops::DerefMut;
use std::os::unix::fs::PermissionsExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Output;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;
use tap::Tap;
use tempfile::TempDir;
use testcontainers::ContainerAsync;
use testcontainers::GenericImage;
use testcontainers::ImageExt;
use testcontainers::bollard::plugin::Mount;
use testcontainers::bollard::plugin::MountBindOptions;
use testcontainers::bollard::plugin::MountBindOptionsPropagationEnum;
use testcontainers::bollard::plugin::MountType;
use testcontainers::core::WaitFor;
use testcontainers::runners::AsyncRunner;
use tokio::fs;
use tokio::process::Command;
use tokio::runtime::Builder;
use tracing::error;

enum ChrootError {
    Unshare = 1,
    SetHostname,
    MountRoot,
    MountOverlay,
    MkDir,
    Touch,
    MountBind,
    Chroot,
    Chdir,
}

impl ChrootError {
    const MASK_LEN: u32 = 24;
    const MASK_SYS_ERROR: i32 = (u32::MAX >> (u32::BITS - Self::MASK_LEN)) as i32;
    const MASK_CHROOT_ERROR: i32 = !Self::MASK_SYS_ERROR;

    fn encode(self, err: io::Error) -> io::Error {
        let errno = err.raw_os_error().unwrap_or(0) & Self::MASK_SYS_ERROR;
        io::Error::from_raw_os_error(errno | ((self as i32) << Self::MASK_LEN))
    }

    fn decode(err: io::Error) -> io::Error {
        let Some(errno) = err.raw_os_error() else {
            return err;
        };
        let err_chroot = errno & Self::MASK_CHROOT_ERROR;
        if err_chroot == 0 {
            return err;
        }
        let info = match err_chroot >> Self::MASK_LEN {
            x if x == Self::Unshare as i32 => Some("Failed to unshare"),
            x if x == Self::SetHostname as i32 => Some("Failed to set hostname"),
            x if x == Self::MountRoot as i32 => Some("Failed to mount private root"),
            x if x == Self::MountOverlay as i32 => Some("Failed to mount overlay root"),
            x if x == Self::MountBind as i32 => Some("Failed to mount bind"),
            x if x == Self::MkDir as i32 => Some("Failed to make directory"),
            x if x == Self::Touch as i32 => Some("Failed to touch file"),
            x if x == Self::Chroot as i32 => Some("Failed to chroot"),
            x if x == Self::Chdir as i32 => Some("Failed to chdir"),
            _ => None,
        };
        if let Some(info) = info {
            let err = io::Error::from_raw_os_error(errno & Self::MASK_SYS_ERROR);
            io::Error::other(format!("{info}: {err}"))
        } else {
            err
        }
    }
}

/// Represents a bind mount from a source path to a destination path.
pub struct BindMount<'a> {
    pub src: &'a Path,
    pub dst: &'a Path,
}

impl<'a> BindMount<'a> {
    /// Creates a new `BindMount` with the given source and destination paths.
    pub fn new(src: &'a Path, dst: &'a Path) -> Self {
        Self { src, dst }
    }
}

/// Trait to extend `Command` with the ability to run within a chroot environment.
trait WithinChroot {
    /// Configures the command to run within a chroot environment using the specified overlay
    /// filesystem, root filesystem, and bind mounts.
    ///
    /// `rootfs` is the overlay read-only layer, so it must stay unchanged while the process is
    /// running.
    fn within_chroot<'a>(
        &mut self,
        overlay: Overlay,
        rootfs: &Path,
        binds: impl IntoIterator<Item = BindMount<'a>>,
    ) -> &mut Self;
}

impl WithinChroot for Command {
    fn within_chroot<'a>(
        &mut self,
        overlay: Overlay,
        rootfs: &Path,
        binds: impl IntoIterator<Item = BindMount<'a>>,
    ) -> &mut Self {
        assert_valid_path_for_overlay(rootfs);
        let mut dirs_to_create = vec![];
        let mut files_to_create = vec![];
        let mut add_recursive = |path: &Path, file: bool| {
            let parent = if let Some(parent) = path.parent() {
                parent.iter().fold(rootfs.to_path_buf(), |acc, p| {
                    let dir = acc.join(p);
                    dirs_to_create.push(
                        CString::new(dir.to_string_lossy().as_bytes())
                            .expect("within_chroot: failed to create CString for directory"),
                    );
                    dir
                })
            } else {
                rootfs.to_path_buf()
            };
            if file {
                files_to_create.push(
                    CString::new(
                        parent
                            .join(path.file_name().unwrap())
                            .to_string_lossy()
                            .as_bytes(),
                    )
                    .expect("within_chroot: failed to create CString for file"),
                );
            } else {
                dirs_to_create.push(
                    CString::new(
                        parent
                            .join(path.file_name().unwrap())
                            .to_string_lossy()
                            .as_bytes(),
                    )
                    .expect("within_chroot: failed to create CString for directory"),
                );
            }
        };

        add_recursive(Path::new("proc"), false);
        add_recursive(Path::new("sys"), false);
        add_recursive(Path::new("dev"), false);
        add_recursive(Path::new("etc/resolv.conf"), true);

        let binds: Vec<_> = iter::once((
            CString::new("/proc").expect("within_chroot: failed to create CString for /proc"),
            CString::new(rootfs.join("proc").to_string_lossy().as_bytes())
                .expect("within_chroot: failed to create CString for /proc mount point"),
        ))
        .chain(iter::once((
            CString::new("/sys").expect("within_chroot: failed to create CString for /sys"),
            CString::new(rootfs.join("sys").to_string_lossy().as_bytes())
                .expect("within_chroot: failed to create CString for /sys mount point"),
        )))
        .chain(iter::once((
            CString::new("/dev").expect("within_chroot: failed to create CString for /dev"),
            CString::new(rootfs.join("dev").to_string_lossy().as_bytes())
                .expect("within_chroot: failed to create CString for /dev mount point"),
        )))
        .chain(iter::once((
            CString::new("/etc/resolv.conf")
                .expect("within_chroot: failed to create CString for /etc/resolv.conf"),
            CString::new(
                rootfs
                    .join("etc")
                    .join("resolv.conf")
                    .to_string_lossy()
                    .as_bytes(),
            )
            .expect("within_chroot: failed to create CString for /etc/resolv.conf mount point"),
        )))
        .chain(binds.into_iter().map(|bind| {
            let mut components = bind.dst.components();
            assert_eq!(
                components.next(),
                Some(Component::RootDir),
                "within_chroot: bind destination must be an absolute path: {:?}",
                bind.dst
            );
            assert!(
                matches!(components.next(), Some(Component::Normal(_))),
                "within_chroot: bind destination must be an absolute path below '/' \
                    without '..' components: {:?}",
                bind.dst
            );
            components.for_each(|component| {
                assert!(
                    matches!(component, Component::Normal(_)),
                    "within_chroot: bind destination must not contain '..' components: {:?}",
                    bind.dst
                );
            });
            let dst = bind
                .dst
                .strip_prefix("/")
                .expect("within_chroot: failed to strip prefix from bind destination");
            add_recursive(dst, bind.src.is_file());
            (
                CString::new(bind.src.to_string_lossy().as_bytes())
                    .expect("within_chroot: failed to create CString for bind source"),
                CString::new(rootfs.join(dst).to_string_lossy().as_bytes())
                    .expect("within_chroot: failed to create CString for bind destination"),
            )
        }))
        .collect();

        // Sort and deduplicate the directories and files to create
        dirs_to_create.sort();
        dirs_to_create.dedup();
        files_to_create.sort();
        files_to_create.dedup();

        let overlay_options = CString::new(
            format!(
                "lowerdir={rootfs},upperdir={upperdir},workdir={workdir},userxattr",
                rootfs = rootfs.to_string_lossy(),
                upperdir = overlay.upperdir.to_string_lossy(),
                workdir = overlay.workdir.to_string_lossy()
            )
            .as_bytes(),
        )
        .expect("within_chroot: failed to create CString for overlay options");
        let rootfs = CString::new(rootfs.to_string_lossy().as_bytes())
            .expect("within_chroot: failed to create CString for rootfs");

        unsafe {
            // SAFETY: We must not allocate memory in this closure, as it is called after fork()
            // and before exec().
            self.pre_exec(move || {
                sched::unshare(sched::CloneFlags::CLONE_NEWNS | sched::CloneFlags::CLONE_NEWUTS)
                    .map_err(|err| ChrootError::Unshare.encode(err.into()))?;

                unistd::sethostname("e2etest-chroot")
                    .map_err(|e| ChrootError::SetHostname.encode(e.into()))?;

                // Stop mount events from propagating back to the host
                mount::mount(
                    None::<&str>,
                    &b"/"[..],
                    None::<&str>,
                    MsFlags::MS_REC | MsFlags::MS_PRIVATE,
                    None::<&str>,
                )
                .map_err(|err| ChrootError::MountRoot.encode(err.into()))?;

                mount::mount(
                    Some(&b"overlay"[..]),
                    rootfs.as_c_str(),
                    Some(&b"overlay"[..]),
                    MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
                    Some(overlay_options.as_c_str()),
                )
                .map_err(|err| ChrootError::MountOverlay.encode(err.into()))?;

                for dir in dirs_to_create.iter() {
                    if let Err(err) = unistd::mkdir(dir.as_c_str(), Mode::from_bits_truncate(0o755))
                        && err != Errno::EEXIST
                    {
                        return Err(ChrootError::MkDir.encode(err.into()));
                    }
                }
                for file in files_to_create.iter() {
                    fcntl::open(
                        file.as_c_str(),
                        OFlag::O_CREAT | OFlag::O_RDONLY,
                        Mode::from_bits_truncate(0o644),
                    )
                    .map_err(|err| ChrootError::Touch.encode(err.into()))?;
                }

                for (src, dst) in binds.iter() {
                    mount::mount(
                        Some(src.as_c_str()),
                        dst.as_c_str(),
                        None::<&str>,
                        MsFlags::MS_BIND | MsFlags::MS_REC,
                        None::<&str>,
                    )
                    .map_err(|err| ChrootError::MountBind.encode(err.into()))?;
                }

                unistd::chroot(rootfs.as_c_str())
                    .map_err(|err| ChrootError::Chroot.encode(err.into()))?;

                unistd::chdir(&b"/"[..]).map_err(|err| ChrootError::Chdir.encode(err.into()))?;

                Ok(())
            });
        }
        self
    }
}

/// Represents an overlay filesystem with upper and work directories.
struct Overlay {
    upperdir: PathBuf,
    workdir: PathBuf,
}

/// Represents a guard that ensures the temporary directories for the overlay filesystem are
/// cleaned up.
///
/// The `OverlayGuard` must be kept alive until the process started with the corresponding
/// `Overlay` has exited.
struct OverlayGuard {
    _upperdir: TempDir,
    _workdir: TempDir,
}

impl Overlay {
    /// Creates a new `Overlay` with temporary upper and work directories within the specified
    /// `tempdir`.
    async fn new(tempdir: &Path) -> (Self, OverlayGuard) {
        assert_valid_path_for_overlay(tempdir);

        let upperdir = TempDir::new_in(tempdir)
            .expect("Overlay::new: failed to create temporary directory for upperdir");
        fs::set_permissions(upperdir.path(), Permissions::from_mode(0o755))
            .await
            .expect("Overlay::new: failed to set permissions for upperdir");
        let workdir = TempDir::new_in(tempdir)
            .expect("Overlay::new: failed to create temporary directory for workdir");
        (
            Overlay {
                upperdir: upperdir.path().to_path_buf(),
                workdir: workdir.path().to_path_buf(),
            },
            OverlayGuard {
                _upperdir: upperdir,
                _workdir: workdir,
            },
        )
    }
}

struct DockerExport {
    dir: TempDir,
    container: ContainerAsync<GenericImage>,
    children: Arc<Mutex<HashMap<usize, ChildState>>>,
    _flock: Flock<File>,
}

pub struct Child {
    id: usize,
    siblings: Arc<Mutex<HashMap<usize, ChildState>>>,
}

impl Child {
    pub async fn kill(self) -> io::Result<()> {
        let Some(mut child_state) = self
            .siblings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id)
        else {
            return Ok(());
        };
        child_state.child.kill().await
    }
}

struct ChildState {
    child: tokio::process::Child,
    _overlay_guard: OverlayGuard,
}

/// Represents a Docker root filesystem exported from a running container.
pub struct DockerRootfs {
    name_tag: String,
    docker_export: Option<DockerExport>,
    next_child_id: AtomicUsize,
    rootfs_dir: PathBuf,
    overlays_dir: PathBuf,
}

impl DockerRootfs {
    const CONTAINER_DIR: &str = "/e2etest-chroot";
    const ROOTFS_DIR: &str = "rootfs";
    const OVERLAYS_DIR: &str = "overlays";
    const FLOCK_NAME: &str = "flock";

    /// Creates a new `DockerRootfs` by starting a container from the specified image name.
    ///
    /// The name of the image is in the format `name[:tag]`, where `tag` is optional and defaults
    /// to `latest`.
    ///
    /// The started container exports its root filesystem to a temporary directory within the
    /// specified `tempdir`. The container provides overlay directories also within the specified
    /// `tempdir`. Therefore, the specified `tempdir` must exist for the lifetime of the
    /// `DockerRootfs` instance, as it is used for the mount for the container.
    pub async fn new(image: &str, tempdir: &Path) -> DockerRootfs {
        assert_valid_path_for_overlay(tempdir);

        let (name, tag) = extract_docker_name_tag(image);

        let name_tag = format!("{name}:{tag}");

        let dir = TempDir::new_in(tempdir).unwrap_or_else(|err| {
            panic!(
                "DockerRootfs::new: failed to create temporary directory \
                for {name_tag} docker export: {err}"
            )
        });
        let rootfs_dir = dir.path().join(Self::ROOTFS_DIR);
        fs::create_dir_all(&rootfs_dir)
            .await
            .expect("DockerRootfs::new: failed to create rootfs directory");
        let overlays_dir = dir.path().join(Self::OVERLAYS_DIR);
        fs::create_dir_all(&overlays_dir)
            .await
            .expect("DockerRootfs::new: failed to create overlays directory");
        let flock = File::create(dir.path().join(Self::FLOCK_NAME))
            .expect("DockerRootfs::new: failed to create flock file");
        let flock = Flock::lock(flock, FlockArg::LockExclusive)
            .expect("DockerRootfs::new: failed to lock flock file");

        let image = GenericImage::new(name, tag);

        let mount = Mount::default().tap_mut(|m| {
            m.source = Some(dir.path().to_string_lossy().to_string());
            m.target = Some(Self::CONTAINER_DIR.to_string());
            m.typ = Some(MountType::BIND);
            m.bind_options = Some(MountBindOptions::default().tap_mut(|bo| {
                bo.propagation = Some(MountBindOptionsPropagationEnum::RSHARED);
            }));
        });
        let container = image
            .with_entrypoint("sh")
            .with_wait_for(WaitFor::message_on_stdout("e2etest-chroot: rootfs mounted"))
            .with_privileged(true)
            .with_user("root")
            .with_cmd([
                "-c".to_string(),
                format!(
                    "trap 'umount {container_dir}/{rootfs_dir} ; exit 0' TERM ; \
                    command -v flock >/dev/null \
                    && mount --bind / {container_dir}/{rootfs_dir} \
                    && echo \"e2etest-chroot: rootfs mounted\" \
                    && {{ flock {container_dir}/{flock_name} true & wait ; }} ; \
                    umount {container_dir}/{rootfs_dir}",
                    container_dir = Self::CONTAINER_DIR,
                    rootfs_dir = Self::ROOTFS_DIR,
                    flock_name = Self::FLOCK_NAME,
                ),
            ])
            .with_host_config_modifier(move |hc| {
                hc.mounts.get_or_insert_with(Vec::new).push(mount.clone());
            })
            .start()
            .await
            .unwrap_or_else(|err| {
                panic!(
                    "DockerRootfs::new: failed to start {name_tag} container \
                    to export rootfs: {err}"
                )
            });
        assert!(
            fs::try_exists(rootfs_dir.join("bin"))
                .await
                .expect("DockerRootfs::new: failed to check if rootfs directory is exported"),
            "DockerRootfs::new: rootfs directory does not exist after starting \
            {name_tag} container. The tempdir must be on a shared mount, \
            and the namespace must receive mount events from the host (slave not private)."
        );
        Self {
            name_tag,
            docker_export: Some(DockerExport {
                dir,
                container,
                children: Arc::new(Mutex::new(HashMap::new())),
                _flock: flock,
            }),
            next_child_id: AtomicUsize::new(0),
            rootfs_dir,
            overlays_dir,
        }
    }

    /// Stops the running container and cleans up the temporary directory used for exporting the
    /// root filesystem. If stopping the container fails, the temporary directory will not be
    /// deleted and you will need to delete it manually.
    pub async fn stop(mut self) {
        let Some(DockerExport {
            dir,
            container,
            children,
            _flock,
        }) = self.docker_export.take()
        else {
            return;
        };
        let children = { mem::take(children.lock().unwrap().deref_mut()) };
        for (_, mut child_state) in children {
            let _ = child_state.child.kill().await;
        }

        if let Err(err) = container.stop().await {
            error!(
                "Failed to stop {name_tag} container: {err}. \
                The temporary directory won't be deleted, you can delete it manually: {dir:?}",
                name_tag = self.name_tag,
            );
            _ = dir.keep();
        }
    }

    pub async fn spawn<'a>(
        &self,
        mut cmd: Command,
        binds: impl IntoIterator<Item = BindMount<'a>>,
    ) -> io::Result<Child> {
        let Some(docker_export) = self.docker_export.as_ref() else {
            return Err(io::Error::other(
                "DockerRootfs::spawn: docker_export is None",
            ));
        };
        let (overlay, _overlay_guard) = Overlay::new(&self.overlays_dir).await;
        let child = cmd
            .within_chroot(overlay, &self.rootfs_dir, binds)
            .spawn()
            .map_err(ChrootError::decode)?;
        let child_state = ChildState {
            child,
            _overlay_guard,
        };

        let id = self.next_child_id.fetch_add(1, Ordering::Relaxed);

        let siblings = Arc::clone(&docker_export.children);
        siblings.lock().unwrap().insert(id, child_state);

        Ok(Child { id, siblings })
    }

    pub async fn output<'a>(
        &self,
        mut cmd: Command,
        binds: impl IntoIterator<Item = BindMount<'a>>,
    ) -> io::Result<Output> {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        let child = self.spawn(cmd, binds).await?;

        let child_state = child
            .siblings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&child.id)
            .expect("DockerRootfs::output: child state not found");
        child_state.child.wait_with_output().await
    }
}

impl Drop for DockerRootfs {
    fn drop(&mut self) {
        if let Some(docker_export) = self.docker_export.take() {
            let name_tag = self.name_tag.clone();
            let next_child_id = AtomicUsize::new(self.next_child_id.load(Ordering::Relaxed));
            let rootfs_dir = self.rootfs_dir.clone();
            let overlays_dir = self.overlays_dir.clone();
            _ = thread::spawn(move || {
                let Ok(runtime) = Builder::new_current_thread().enable_all().build() else {
                    error!(
                        "Failed to create tokio runtime to stop {name_tag} container. \
                        The {name_tag} container won't be stopped \
                        and the temporary directory won't be deleted, \
                        you can delete it manually: {dir:?}",
                        dir = docker_export.dir,
                    );
                    _ = docker_export.dir.keep();
                    return;
                };
                runtime.block_on(async move {
                    DockerRootfs {
                        name_tag,
                        docker_export: Some(docker_export),
                        next_child_id,
                        rootfs_dir,
                        overlays_dir,
                    }
                    .stop()
                    .await;
                });
            })
            .join();
        }
    }
}

/// Extracts the Docker image name and tag from a given string. If the tag is not specified, it
/// defaults to "latest".
fn extract_docker_name_tag(name: &str) -> (&str, &str) {
    if let Some((name, tag)) = name.rsplit_once(':')
        && !tag.contains('/')
    {
        (name, tag)
    } else {
        (name, "latest")
    }
}

fn assert_valid_path_for_overlay(path: &Path) {
    assert!(
        !path.to_string_lossy().contains(','),
        "path {path:?} for overlay mount for container contains a comma, which is not allowed"
    );
    assert!(
        !path.to_string_lossy().contains(':'),
        "path {path:?} for overlay mount for container contains a colon, which is not allowed"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_docker_name_tag() {
        assert_eq!(extract_docker_name_tag("ubuntu"), ("ubuntu", "latest"));
        assert_eq!(extract_docker_name_tag("ubuntu:20.04"), ("ubuntu", "20.04"));
        assert_eq!(
            extract_docker_name_tag("myregistry.com/myimage:1.0"),
            ("myregistry.com/myimage", "1.0")
        );
        assert_eq!(
            extract_docker_name_tag("myregistry.com/myimage"),
            ("myregistry.com/myimage", "latest")
        );
        assert_eq!(
            extract_docker_name_tag("myregistry.com:5000/myimage"),
            ("myregistry.com:5000/myimage", "latest")
        );
        assert_eq!(
            extract_docker_name_tag("myregistry.com:5000/myimage:1.0"),
            ("myregistry.com:5000/myimage", "1.0")
        );
    }
}
