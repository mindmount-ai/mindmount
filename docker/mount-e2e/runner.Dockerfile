FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates git build-essential autoconf automake libtool pkg-config perl \
      python3 python3-pytest vim-tiny procps util-linux coreutils findutils grep sed \
      xfslibs-dev uuid-dev libattr1-dev libacl1-dev libaio-dev libgdbm-dev \
  && rm -rf /var/lib/apt/lists/*
RUN git clone https://github.com/fleetfs/pjdfstest /opt/pjdfstest \
 && cd /opt/pjdfstest && git checkout d3beed6f5f15c204a8af3df2f518241931a42e94 \
 && autoreconf -ifs && ./configure && make pjdfstest
# Only fsx is used, so only it (and the library it links) is built, not the whole suite.
RUN git clone --depth 1 --branch fleetfs-xfs-v2026.03.20 https://github.com/fleetfs/fuse-xfstests /opt/xfstests \
 && cd /opt/xfstests && make include/builddefs && make -C lib && make -C ltp fsx \
 && cp ltp/fsx /usr/local/bin/fsx
# /tests is mounted read-only.
ENV PYTHONDONTWRITEBYTECODE=1
