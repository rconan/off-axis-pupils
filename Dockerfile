# GMT off-axis pupils AWS Batch job, built from the parent directory of crseo and off-axis-pupils:
#   docker build -f off-axis-pupils/Dockerfile -t off-axis-pupils ..
# (deploy.sh does it), the build context is filtered by Dockerfile.dockerignore
ARG CUDA=12.1.1
FROM nvidia/cuda:${CUDA}-devel-ubuntu22.04 AS builder
RUN apt-get update && \
    apt-get install -y --no-install-recommends build-essential ca-certificates clang cmake curl \
      libclang-dev noweb pkg-config && \
    rm -rf /var/lib/apt/lists/*
ARG RUST=1.100.1
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain ${RUST}
# CUDAARCHS sets CMAKE_CUDA_ARCHITECTURES of the CEO build:
# 75: T4 (g4dn), 86: A10G (g5) and RTX 30x0, 89: L4 (g6)
ENV PATH=/root/.cargo/bin:/usr/local/cuda/bin:$PATH \
    CUDACXX=/usr/local/cuda/bin/nvcc \
    CUDAARCHS="75;86;89" \
    CARGO_TARGET_DIR=/target
WORKDIR /src
COPY crseo crseo
COPY off-axis-pupils off-axis-pupils
RUN cd off-axis-pupils && \
    cargo build --release --locked -p off-axis-pupils-job && \
    cp /target/release/off-axis-pupils-job /usr/local/bin/

FROM nvidia/cuda:${CUDA}-runtime-ubuntu22.04
RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates && \
    rm -rf /var/lib/apt/lists/*
COPY --from=builder /usr/local/bin/off-axis-pupils-job /usr/local/bin/off-axis-pupils-job
# the mirror mode files are downloaded here from MODES_URL
ENV GMT_MODES_PATH=/tmp/gmtMirrors
ENTRYPOINT ["off-axis-pupils-job"]
