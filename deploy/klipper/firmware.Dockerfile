# Builds Klipper MCU firmware. The Klipper version must match the klippy host on the Pi.
#   docker buildx build -f deploy/klipper/firmware.Dockerfile --output type=local,dest=out deploy/klipper
# Output: out/firmware.bin (copy to the SKR Mini E3 v3's SD card as firmware.bin and power-cycle).
FROM debian:bookworm-slim AS build
ARG KLIPPER_REF=v0.14.0
ARG KLIPPER_COMMIT=c9559fa04ec6b11fb1a9a1610903546319fcf310
RUN apt-get update && apt-get install -y --no-install-recommends \
      git ca-certificates make cpp python3 gcc-arm-none-eabi libnewlib-arm-none-eabi binutils-arm-none-eabi \
    && rm -rf /var/lib/apt/lists/*
RUN git clone --depth 1 --branch "$KLIPPER_REF" https://github.com/Klipper3d/klipper.git /klipper \
    && test "$(git -C /klipper rev-parse HEAD)" = "$KLIPPER_COMMIT"
WORKDIR /klipper
COPY ender5-skr-mini-e3-v3.config .config
RUN make olddefconfig && make -j"$(nproc)" \
    && cp .config /klipper/out/firmware.config \
    && cp out/klipper.bin out/firmware.bin && sha256sum out/firmware.bin > out/firmware.bin.sha256

FROM scratch
COPY --from=build /klipper/out/firmware.bin /klipper/out/firmware.bin.sha256 /klipper/out/firmware.config /
