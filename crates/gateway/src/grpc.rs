use std::net::SocketAddr;
use std::sync::Arc;

use futures_util::StreamExt;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};
use vfs_core::{ByteRange as CoreByteRange, ListOptions, NodeKind, VfsEngine, VfsError, VfsNode};

pub mod proto {
    tonic::include_proto!("clouddrive.vfs.v1");
}

use proto::vfs_service_server::{VfsService, VfsServiceServer};
use proto::{
    ActivePrefetchHintMessage, CancelFilePrefetchReply, CancelFilePrefetchRequest,
    GetActivePrefetchHintsReply, GetActivePrefetchHintsRequest, GetStatusRequest,
    GetStatusResponse, ListDirRequest, ListDirResponse, ListMountsRequest, ListMountsResponse,
    MountSummary, NodeKind as ProtoNodeKind, PrefetchFileRangesReply, PrefetchFileRangesRequest,
    ReadRangeChunk, ReadRangeRequest, StatRequest, StatResponse, VfsNodeMessage,
};

pub struct VfsGrpcService {
    engine: Arc<VfsEngine>,
}

impl VfsGrpcService {
    pub fn new(engine: Arc<VfsEngine>) -> Self {
        Self { engine }
    }
}

#[tonic::async_trait]
impl VfsService for VfsGrpcService {
    type ReadRangeStream = ReceiverStream<Result<ReadRangeChunk, Status>>;

    async fn get_status(
        &self,
        _request: Request<GetStatusRequest>,
    ) -> Result<Response<GetStatusResponse>, Status> {
        let status = self.engine.status().await.map_err(map_grpc_err)?;
        Ok(Response::new(GetStatusResponse {
            version: status.version,
            uptime_secs: status.uptime_secs,
            active_mounts: status.active_mounts as u32,
            cache_hits: status.cache.chunk_hits,
            cache_misses: status.cache.chunk_misses,
            bytes_served: status.cache.bytes_served,
        }))
    }

    async fn list_mounts(
        &self,
        _request: Request<ListMountsRequest>,
    ) -> Result<Response<ListMountsResponse>, Status> {
        let mounts = self.engine.list_mounts().await.map_err(map_grpc_err)?;
        let summaries = mounts
            .into_iter()
            .map(|m| MountSummary {
                id: m.id,
                name: m.name,
                mount_path: m.mount_path,
                provider_type: m.provider_type,
                enabled: m.enabled,
            })
            .collect();
        Ok(Response::new(ListMountsResponse { mounts: summaries }))
    }

    async fn list_dir(
        &self,
        request: Request<ListDirRequest>,
    ) -> Result<Response<ListDirResponse>, Status> {
        let req = request.into_inner();
        let opts = ListOptions {
            force_refresh: req.force_refresh,
            ..ListOptions::default()
        };
        let nodes = self
            .engine
            .list_dir(&req.mount_id, &req.virtual_path, &opts)
            .await
            .map_err(map_grpc_err)?;
        Ok(Response::new(ListDirResponse {
            nodes: nodes.into_iter().map(node_to_proto).collect(),
        }))
    }

    async fn stat(&self, request: Request<StatRequest>) -> Result<Response<StatResponse>, Status> {
        let req = request.into_inner();
        let node = self
            .engine
            .stat(&req.mount_id, &req.virtual_path)
            .await
            .map_err(map_grpc_err)?;
        Ok(Response::new(StatResponse {
            node: Some(node_to_proto(node)),
        }))
    }

    async fn read_range(
        &self,
        request: Request<ReadRangeRequest>,
    ) -> Result<Response<Self::ReadRangeStream>, Status> {
        let req = request.into_inner();
        let end = if req.length == 0 {
            u64::MAX
        } else {
            req.offset.saturating_add(req.length)
        };
        let (_, mut stream) = self
            .engine
            .read_range_stream(&req.mount_id, &req.virtual_path, req.offset, end)
            .await
            .map_err(map_grpc_err)?;

        let (tx, rx) = mpsc::channel(8);
        let mut cursor = req.offset;
        tokio::spawn(async move {
            while let Some(item) = stream.next().await {
                match item {
                    Ok(bytes) => {
                        let len = bytes.len() as u64;
                        let chunk = ReadRangeChunk {
                            offset: cursor,
                            data: bytes.to_vec(),
                        };
                        cursor += len;
                        if tx.send(Ok(chunk)).await.is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Err(map_grpc_err(err))).await;
                        break;
                    }
                }
            }
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn prefetch_file_ranges(
        &self,
        request: Request<PrefetchFileRangesRequest>,
    ) -> Result<Response<PrefetchFileRangesReply>, Status> {
        let req = request.into_inner();
        let ranges = req
            .ranges
            .into_iter()
            .map(|r| CoreByteRange {
                start: r.start,
                end: r.end,
            })
            .collect();
        let ttl = if req.ttl_secs == 0 { 30 } else { req.ttl_secs };
        let reply = self
            .engine
            .submit_prefetch_hint(&req.mount_id, &req.virtual_path, ranges, ttl)
            .await
            .map_err(map_grpc_err)?;
        Ok(Response::new(PrefetchFileRangesReply {
            hint_id: reply.hint_id,
            accepted_range_count: reply.accepted_range_count as u32,
            rejected_range_count: reply.rejected_range_count as u32,
        }))
    }

    async fn cancel_file_prefetch(
        &self,
        request: Request<CancelFilePrefetchRequest>,
    ) -> Result<Response<CancelFilePrefetchReply>, Status> {
        let cancelled = self.engine.cancel_prefetch_hint(&request.into_inner().hint_id);
        Ok(Response::new(CancelFilePrefetchReply { cancelled }))
    }

    async fn get_active_prefetch_hints(
        &self,
        _request: Request<GetActivePrefetchHintsRequest>,
    ) -> Result<Response<GetActivePrefetchHintsReply>, Status> {
        let hints = self
            .engine
            .list_active_prefetch_hints()
            .into_iter()
            .map(|h| ActivePrefetchHintMessage {
                hint_id: h.hint_id,
                mount_id: h.mount_id,
                virtual_path: h.path,
                range_count: h.range_count as u32,
                expires_at_unix: h.expires_at.timestamp(),
            })
            .collect();
        Ok(Response::new(GetActivePrefetchHintsReply { hints }))
    }
}

/// 启动 tonic gRPC 服务（默认仅绑定本地回环地址）
pub async fn serve_grpc(
    engine: Arc<VfsEngine>,
    addr: SocketAddr,
) -> Result<(), tonic::transport::Error> {
    let service = VfsServiceServer::new(VfsGrpcService::new(engine));
    tonic::transport::Server::builder()
        .add_service(service)
        .serve(addr)
        .await
}

fn node_to_proto(node: VfsNode) -> VfsNodeMessage {
    VfsNodeMessage {
        id: node.id,
        parent_id: node.parent_id,
        name: node.name,
        kind: match node.kind {
            NodeKind::File => ProtoNodeKind::File as i32,
            NodeKind::Directory => ProtoNodeKind::Directory as i32,
        },
        size: node.size,
        modified_at_unix: node.modified_at.map(|dt| dt.timestamp()).unwrap_or(0),
        hash: node.hash.unwrap_or_default(),
    }
}

fn map_grpc_err(err: VfsError) -> Status {
    match err {
        VfsError::NotFound(m) | VfsError::MountNotFound(m) => Status::not_found(m),
        VfsError::InvalidPath(m) | VfsError::Config(m) => Status::invalid_argument(m),
        VfsError::AlreadyExists(m) => Status::already_exists(m),
        VfsError::Unsupported(m) => Status::unimplemented(m),
        VfsError::AuthExpired(m) => Status::unauthenticated(m),
        VfsError::RateLimited(m) => Status::resource_exhausted(m),
        other => Status::internal(other.to_string()),
    }
}
