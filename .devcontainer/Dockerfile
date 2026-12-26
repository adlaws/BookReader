FROM mcr.microsoft.com/devcontainers/base:ubuntu-24.04

RUN apt-get update && export DEBIAN_FRONTEND=noninteractive \
    && apt-get install -y --no-install-recommends \
        build-essential \
        file \
        libasound2-dev \
        libayatana-appindicator3-dev \
        libdbus-1-dev \
        libgtk-3-dev \
        librsvg2-dev \
        libssl-dev \
        libwebkit2gtk-4.1-dev \
        libxdo-dev \
        patchelf \
        pkg-config \
        rpm \
        xvfb \
    && rm -rf /var/lib/apt/lists/*

# CUDA 13.0 build toolchain for `--features qwen-cuda` (nvcc compiles candle's kernels; cuBLAS, cuRAND
# and NVRTC match the *_13 runtime DLLs the Windows build ships). Only the pieces candle needs are
# installed, not the full toolkit. The driver (libcuda) and GPU devices come from the host via
# `--gpus=all` and the NVIDIA Container Toolkit; CUDA 13.0 needs host driver 580 or newer.
ARG CUDA_MAJOR_MINOR=13-0
RUN curl -fsSLo /tmp/cuda-keyring.deb \
        https://developer.download.nvidia.com/compute/cuda/repos/ubuntu2404/x86_64/cuda-keyring_1.1-1_all.deb \
    && dpkg -i /tmp/cuda-keyring.deb && rm /tmp/cuda-keyring.deb \
    && apt-get update && export DEBIAN_FRONTEND=noninteractive \
    && apt-get install -y --no-install-recommends \
        cuda-crt-${CUDA_MAJOR_MINOR} \
        cuda-cudart-dev-${CUDA_MAJOR_MINOR} \
        cuda-driver-dev-${CUDA_MAJOR_MINOR} \
        cuda-nvcc-${CUDA_MAJOR_MINOR} \
        cuda-nvrtc-dev-${CUDA_MAJOR_MINOR} \
        libcublas-dev-${CUDA_MAJOR_MINOR} \
        libcurand-dev-${CUDA_MAJOR_MINOR} \
    && rm -rf /var/lib/apt/lists/*

ENV CUDA_HOME=/usr/local/cuda \
    CUDA_PATH=/usr/local/cuda \
    PATH=/usr/local/cuda/bin:${PATH} \
    LD_LIBRARY_PATH=/usr/local/cuda/lib64
