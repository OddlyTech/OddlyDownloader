//! Source inspection never changes the task store or opens an output file.

use super::*;
use crate::preview::ProbeRequest;

const MAX_PREVIEWS: usize = 8;
const PREVIEW_TIMEOUT: Duration = Duration::from_secs(30);

impl Controller {
    pub(super) fn probe_source(&mut self, mut request: ProbeRequest, mut reply: Reply) {
        let mut prepare = || -> Result<_, CommandError> {
            if self.previews.len() >= MAX_PREVIEWS {
                return Err(CommandError::Conflict);
            }
            request.options.get_or_insert(TaskOptions {
                connections: self.settings.connections,
                max_retries: self.settings.max_retries,
                no_proxy: false,
                proxy: self.settings.proxy.clone(),
                allocation: self.settings.allocation,
                checksum: None,
            });
            let source = request
                .validate()
                .map_err(|_| CommandError::InvalidRequest)?;
            let options = request.options.as_ref().expect("inserted default options");
            Ok(TransferAccess {
                store: self.secrets.clone(),
                headers: None,
                login: self
                    .store
                    .matching_login(&source)
                    .map_err(|_| CommandError::Storage)?,
                proxy: self
                    .store
                    .matching_proxy_login(&options.effective_proxy())
                    .map_err(|_| CommandError::Storage)?,
            })
        };
        let access = match prepare() {
            Ok(access) => access,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let driver = self.driver.clone();
        let cancel = self.stop.child_token();
        self.previews.spawn(async move {
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => Err(CommandError::Unavailable),
                () = reply.closed() => return,
                result = tokio::time::timeout(PREVIEW_TIMEOUT, driver.probe(request, access, cancel.clone())) => {
                    match result {
                        Ok(Ok(preview)) => Ok(Response::SourcePreview { preview }),
                        Ok(Err(failure)) => Err(CommandError::ProbeFailed { failure }),
                        Err(_) => Err(CommandError::ProbeFailed { failure: TransferFailure::Network }),
                    }
                }
            };
            let _ = reply.send(result);
        });
    }
}
