//! Hardened OS-native local control IPC listener (separate from `discord-ipc-*`).

#[cfg(any(windows, unix))]
pub use native::{Listener, Stream};

#[cfg(windows)]
mod native {
	use crate::game_activity::native::{create_pipe, current_user_dacl};
	use std::io;

	pub type Stream = crate::game_activity::Stream;

	pub struct Listener {
		server: Stream,
		name: String,
		dacl: Vec<u16>,
	}

	impl Listener {
		pub fn bind(endpoint: &agent_ipc::Endpoint) -> io::Result<Self> {
			let agent_ipc::Endpoint::NamedPipe(name) = endpoint;
			let dacl = current_user_dacl()?;
			let server = create_pipe(name, &dacl, true)?;
			Ok(Self {
				server,
				name: name.clone(),
				dacl,
			})
		}

		pub async fn accept(&mut self) -> io::Result<Stream> {
			self.server.connect().await?;
			// Keep the connected instance alive while reserving the next one so no other
			// process can claim the pipe name between requests.
			let next = create_pipe(&self.name, &self.dacl, false)?;
			Ok(std::mem::replace(&mut self.server, next))
		}
	}

	#[cfg(test)]
	mod tests {
		use super::*;
		use agent_ipc::{Endpoint, Method, Request, Response, ResponseData, StatusResult};
		use std::time::Duration;

		#[tokio::test]
		async fn pipe_roundtrip_contention_and_release() {
			let name = format!(
				r"\\.\pipe\serein-control-test-{}-{}",
				std::process::id(),
				getrandom::u64().unwrap()
			);
			let endpoint = Endpoint::NamedPipe(name);
			let mut listener = Listener::bind(&endpoint).unwrap();
			assert!(Listener::bind(&endpoint).is_err());

			let server = tokio::spawn(async move {
				let mut stream = listener.accept().await.unwrap();
				let frame = agent_ipc::read_frame(&mut stream, agent_ipc::MAX_REQUEST_BYTES)
					.await
					.unwrap();
				let req: Request = serde_json::from_slice(&frame).unwrap();
				assert_eq!(req.method, Method::Status);
				let resp = Response::ok(ResponseData::Status(StatusResult {
					protocol_version: agent_ipc::PROTOCOL_VERSION,
					connected: false,
					authenticated: false,
					demo: true,
					account: None,
					allowed_channel_count: 0,
					allow_all: false,
					socket: "pipe".into(),
					pending_send_confirmation: false,
					staged_draft_count: 0,
					auto_send: false,
				}));
				agent_ipc::write_frame(&mut stream, &resp, agent_ipc::MAX_RESPONSE_BYTES)
					.await
					.unwrap();
			});

			let response = agent_ipc::call(
				&endpoint,
				&Request::new(Method::Status),
				Duration::from_secs(2),
			)
			.await
			.unwrap();
			assert!(response.ok);
			server.await.unwrap();
		}
	}
}

#[cfg(unix)]
mod native {
	use crate::game_activity::native::{effective_uid, remove_stale};
	use std::{
		fs, io,
		os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
		path::{Path, PathBuf},
	};
	use tokio::net::UnixListener;

	pub type Stream = tokio::net::UnixStream;

	pub struct Listener {
		listener: UnixListener,
		path: PathBuf,
		device: u64,
		inode: u64,
		uid: u32,
	}

	impl Listener {
		pub fn bind(endpoint: &agent_ipc::Endpoint) -> io::Result<Self> {
			let agent_ipc::Endpoint::Unix(path) = endpoint;
			Self::bind_named(path)
		}

		fn bind_named(path: &Path) -> io::Result<Self> {
			let uid = effective_uid();
			let directory = path
				.parent()
				.filter(|parent| !parent.as_os_str().is_empty())
				.ok_or_else(|| io::Error::other("Control IPC directory is missing"))?;
			// Create missing parent directories privately without loosening existing permissions.
			std::fs::DirBuilder::new()
				.recursive(true)
				.mode(0o700)
				.create(directory)?;
			let dir_meta = fs::symlink_metadata(directory)?;
			if !dir_meta.is_dir() || dir_meta.uid() != uid || dir_meta.mode() & 0o077 != 0 {
				return Err(io::Error::new(
					io::ErrorKind::PermissionDenied,
					"Control IPC directory must be owned by the current user and private (0700)",
				));
			}
			for ancestor in directory.ancestors().skip(1) {
				let metadata = fs::symlink_metadata(ancestor)?;
				let trusted_owner = metadata.uid() == uid || metadata.uid() == 0;
				let private = metadata.mode() & 0o022 == 0;
				let shared_temp = metadata.uid() == 0 && metadata.mode() & 0o1000 != 0;
				if !metadata.is_dir() || !trusted_owner || !(private || shared_temp) {
					return Err(io::Error::new(
						io::ErrorKind::PermissionDenied,
						"Control IPC directory permissions are unsafe",
					));
				}
			}
			let listener = match UnixListener::bind(path) {
				Err(error)
					if error.kind() == io::ErrorKind::AddrInUse && remove_stale(path, uid) =>
				{
					UnixListener::bind(path)?
				}
				result => result?,
			};
			let metadata = fs::symlink_metadata(path)?;
			let owned = Self {
				listener,
				path: path.into(),
				device: metadata.dev(),
				inode: metadata.ino(),
				uid,
			};
			fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
			Ok(owned)
		}

		pub async fn accept(&mut self) -> io::Result<Stream> {
			loop {
				let (stream, _) = self.listener.accept().await?;
				if stream
					.peer_cred()
					.is_ok_and(|credentials| credentials.uid() == self.uid)
				{
					return Ok(stream);
				}
			}
		}
	}

	impl Drop for Listener {
		fn drop(&mut self) {
			if let Ok(metadata) = fs::symlink_metadata(&self.path)
				&& metadata.file_type().is_socket()
				&& metadata.dev() == self.device
				&& metadata.ino() == self.inode
			{
				let _ = fs::remove_file(&self.path);
			}
		}
	}

	#[cfg(test)]
	mod tests {
		use super::*;
		use agent_ipc::{Endpoint, Method, Request, Response, ResponseData, StatusResult};
		use std::time::Duration;

		#[tokio::test]
		async fn control_socket_permissions_roundtrip_stale_recovery_and_cleanup() {
			const CHILD: &str = "SEREIN_TEST_CONTROL_SOCKET_CHILD";
			if std::env::var_os(CHILD).is_none() {
				let mut child = std::process::Command::new(std::env::current_exe().unwrap())
					.args([
						"--exact",
						"local_control::native::tests::control_socket_permissions_roundtrip_stale_recovery_and_cleanup",
						"--nocapture",
					])
					.env(CHILD, "1")
					.spawn()
					.unwrap();
				let result = tokio::time::timeout(Duration::from_secs(5), async {
					loop {
						if let Some(status) = child.try_wait()? {
							break Ok::<_, io::Error>(status);
						}
						tokio::time::sleep(Duration::from_millis(10)).await;
					}
				})
				.await;
				if !matches!(result, Ok(Ok(_))) {
					let _ = child.kill();
					let _ = child.wait();
				}
				assert!(
					result
						.expect("control socket child must terminate within five seconds")
						.expect("control socket child status must be readable")
						.success()
				);
				return;
			}

			let temp_dir = tempfile::tempdir().unwrap();
			let root = fs::canonicalize(temp_dir.path()).unwrap();
			let dir = root.join("serein-control");
			let path = dir.join("control.sock");
			let endpoint = Endpoint::Unix(path.clone());

			let mut listener = Listener::bind(&endpoint).unwrap();
			assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
			assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
			assert!(Listener::bind(&endpoint).is_err());

			let endpoint_clone = endpoint.clone();
			let server = tokio::spawn(async move {
				let mut stream = listener.accept().await.unwrap();
				let frame = agent_ipc::read_frame(&mut stream, agent_ipc::MAX_REQUEST_BYTES)
					.await
					.unwrap();
				let req: Request = serde_json::from_slice(&frame).unwrap();
				assert_eq!(req.method, Method::Status);
				let resp = Response::ok(ResponseData::Status(StatusResult {
					protocol_version: agent_ipc::PROTOCOL_VERSION,
					connected: true,
					authenticated: true,
					demo: true,
					account: None,
					allowed_channel_count: 1,
					allow_all: false,
					socket: endpoint_clone.display(),
					pending_send_confirmation: false,
					staged_draft_count: 0,
					auto_send: false,
				}));
				agent_ipc::write_frame(&mut stream, &resp, agent_ipc::MAX_RESPONSE_BYTES)
					.await
					.unwrap();
				listener
			});

			let response = agent_ipc::call(
				&endpoint,
				&Request::new(Method::Status),
				Duration::from_secs(2),
			)
			.await
			.unwrap();
			assert!(response.ok);
			let listener = server.await.unwrap();
			drop(listener);
			assert!(!path.exists());

			// Replacement file must not be removed when dropping the previous listener.
			let listener = Listener::bind(&endpoint).unwrap();
			fs::remove_file(&path).unwrap();
			fs::write(&path, b"replacement").unwrap();
			drop(listener);
			assert_eq!(fs::read(&path).unwrap(), b"replacement");
			fs::remove_file(&path).unwrap();

			// Stale socket from a crashed exit is replaced cleanly.
			drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
			assert!(path.exists());
			drop(Listener::bind(&endpoint).unwrap());
			assert!(!path.exists());

			// Immediate parent directory looser than 0700 must be rejected.
			let public_dir = root.join("public-dir");
			fs::create_dir(&public_dir).unwrap();
			fs::set_permissions(&public_dir, fs::Permissions::from_mode(0o755)).unwrap();
			let err = Listener::bind(&Endpoint::Unix(public_dir.join("control.sock")))
				.err()
				.expect("0755 directory must be rejected");
			assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
		}
	}
}
