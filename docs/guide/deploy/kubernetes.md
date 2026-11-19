# Kubernetes

The mount as a native sidecar in a pod. Back to the [docs index](../README.md); the container setup is explained in [sidecar.md](sidecar.md).

```yaml
spec:
  initContainers:
    - name: mindmount-mount            # native sidecar (Kubernetes 1.29+)
      image: mindmount-mount:latest
      restartPolicy: Always
      args: ["mount", "/shared/fs", "--uid", "1000", "--gid", "1000",
             "--token-file", "/var/run/mindmount/token"]
      env: [{ name: MINDMOUNT_SERVER, value: "http://mindmount:7070" }]
      securityContext: { privileged: true }   # required by Bidirectional propagation
      volumeMounts:
        - { name: fs, mountPath: /shared, mountPropagation: Bidirectional }
        - { name: token, mountPath: /var/run/mindmount, readOnly: true }
      startupProbe:
        exec: { command: ["cat", "/shared/fs/.mindmount/status"] }
        periodSeconds: 1
        failureThreshold: 30
  containers:
    - name: sandbox
      securityContext: { runAsUser: 1000, runAsGroup: 1000 }
      volumeMounts:
        - { name: fs, mountPath: /workspace, mountPropagation: HostToContainer }
  volumes:
    - { name: fs, emptyDir: {} }
    - { name: token, secret: { secretName: mindmount-token } }
```

- The sandbox has no token and no privileges.
- Whoever writes the token file is the platform's job. A common pattern: the platform
  projects a Kubernetes ServiceAccount token into the sidecar only, its backend verifies it
  (TokenReview), looks the sandbox up by pod uid, and returns a short-lived JWT that the
  sidecar writes to the token file. The mount re-reads the file when it changes.
- After a sidecar restart the mount lazily unmounts the stale mount and mounts again.
- gVisor and Kata runtimes may not propagate mounts; verify per runtime.
- A node-level driver could hand the sidecar an open `/dev/fuse` descriptor (`fuser`'s
  `Session::from_fd`) so that `privileged` is not needed. That is feasible and not built.
