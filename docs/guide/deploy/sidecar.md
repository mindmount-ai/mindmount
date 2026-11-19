# Running the mount as a sidecar

Back to the [docs index](../README.md). For Kubernetes, see [kubernetes.md](kubernetes.md).

[`docker/mount/docker-compose.example.yaml`](../../../docker/mount/docker-compose.example.yaml) runs the server, a
mount container and an unprivileged workload that sees the mounted files:

```bash
docker compose -f docker/mount/docker-compose.example.yaml up -d --build
docker compose -f docker/mount/docker-compose.example.yaml exec workload ls -l /workspace/fs
docker compose -f docker/mount/docker-compose.example.yaml down -v
```

- The mount container gets `/dev/fuse`, `SYS_ADMIN` and, on hosts with AppArmor,
  `apparmor:unconfined`. The workload gets nothing.
- A FUSE mount made in one container reaches another container only through a bind mount
  whose source is on a shared mount: `rshared` on the sidecar and `rslave` on the
  workload. On Docker Desktop the source must be inside the Linux VM under
  `/var/lib/docker/...` (other VM paths are not shared); on Linux any path works.
  `MINDMOUNT_SHARE_DIR` sets the parent folder and defaults to
  `/var/lib/docker/mindmount-share`.
- Set `--uid` and `--gid` to the workload's user (the example uses `1000:1000`). The image
  enables `user_allow_other` so the workload can reach the mount.
- Health checks read `/.mindmount/status`. If the sidecar is gone, the mounted folder is
  empty, so check the status file rather than the folder.
- Give the container a `stop_grace_period` longer than the flush deadline plus 5 s
  (the example uses 30 s with the default 20 s deadline) so a stop saves dirty buffers.
- A sidecar that died without unmounting leaves a dead mount in the share folder, which
  blocks `docker compose down -v`. `docker/mount/cleanup-share.sh <share-dir>` lazily
  unmounts it and removes the folder.
