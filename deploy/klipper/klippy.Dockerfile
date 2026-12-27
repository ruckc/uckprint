# Klipper host process (klippy) for printers driven by uckprint's Klipper driver. Same Klipper version as the MCU
# firmware built in ../../Dockerfile (they must match).
#
# Built in CI for amd64 and arm64 (the Pi) without emulation, like uckprint itself: every stage that runs commands
# runs on the build machine. Python packages come as prebuilt wheels for the target platform (pip --platform), and
# klippy's C helper is cross-compiled. The final stage only copies files. Pushed as ghcr.io/ruckc/uckprint:klippy-*.
#
# Volumes: /printer_data/config (printer.cfg, writable: SAVE_CONFIG rewrites it), /printer_data/gcodes (shared with
# uckprint: klipper_gcode_dir), /run/klipper (shared with uckprint: the API socket klippy.sock).
ARG PYTHON=3.12

# Klipper source at the pinned commit.
FROM --platform=$BUILDPLATFORM debian:bookworm-slim AS src
ARG KLIPPER_REF=v0.14.0
ARG KLIPPER_COMMIT=c9559fa04ec6b11fb1a9a1610903546319fcf310
RUN apt-get update && apt-get install -y --no-install-recommends git ca-certificates && rm -rf /var/lib/apt/lists/* \
    && git clone --depth 1 --branch "$KLIPPER_REF" https://github.com/Klipper3d/klipper.git /klipper \
    && test "$(git -C /klipper rev-parse HEAD)" = "$KLIPPER_COMMIT" \
    # klippy reports this version when there is no .git (otherwise "?")
    && git -C /klipper describe --always --tags --long > /klipper/klippy/.version \
    && rm -rf /klipper/.git /klipper/docs /klipper/config/*.cfg.orig \
    && mkdir -p /dirs/printer_data/config /dirs/printer_data/gcodes /dirs/run/klipper

# Python dependencies, installed into a plain directory (PYTHONPATH at runtime). Everything with compiled code comes
# as a target-platform wheel. Two of Klipper's pins have no wheels and are installed from source on the build
# machine: python-can 3.3.4 (pure Python) and markupsafe 1.1.1 (Jinja2 2.11 needs it; its C speedups are optional
# and are removed, so it uses its pure-Python implementation). --no-deps throughout; their dependencies are listed.
FROM --platform=$BUILDPLATFORM python:${PYTHON}-slim-bookworm AS deps
ARG TARGETARCH
ARG PYTHON
COPY --from=src /klipper/scripts/klippy-requirements.txt /req.txt
RUN case "$TARGETARCH" in \
      amd64) plat=x86_64 ;; arm64) plat=aarch64 ;; \
      *) echo "unsupported TARGETARCH $TARGETARCH" >&2; exit 1 ;; \
    esac \
    && pyver=$(echo "$PYTHON" | tr -d .) \
    && grep -viE '^(markupsafe|python-can)' /req.txt > /req-wheels.txt \
    # dependencies of the pinned packages: cffi -> pycparser; python-can 3.3.4 -> wrapt~=1.10, aenum
    && printf '%s\n' pycparser 'wrapt~=1.10' aenum >> /req-wheels.txt \
    && pip install --no-cache-dir --no-deps --target /deps --only-binary=:all: --implementation cp \
         --python-version "$PYTHON" --abi "cp$pyver" --abi abi3 --abi none \
         --platform "manylinux2014_$plat" --platform "manylinux_2_17_$plat" --platform "manylinux_2_28_$plat" \
         --platform "manylinux_2_31_$plat" --platform any -r /req-wheels.txt \
    && grep -iE '^(markupsafe|python-can)' /req.txt | sed 's/#.*//' > /req-src.txt \
    && pip install --no-cache-dir --no-deps --no-binary=:all: --target /deps -r /req-src.txt \
    && rm -f /deps/markupsafe/_speedups*.so \
    && ! find /deps -name '*.so' -newer /req-src.txt | grep . \
    && PYTHONPATH=/deps python -c "import jinja2, markupsafe, can, serial; print('ok', jinja2.__version__, markupsafe.__version__, can.__version__)"

# klippy's C helper (klippy/chelper), with the same flags klippy uses when it builds it itself.
FROM --platform=$BUILDPLATFORM debian:bookworm-slim AS chelper
ARG TARGETARCH
RUN case "$TARGETARCH" in \
      amd64) pkg="gcc-x86-64-linux-gnu libc6-dev"; echo "x86_64-linux-gnu-gcc -mfpmath=sse -msse2" > /cc ;; \
      arm64) pkg="gcc-aarch64-linux-gnu libc6-dev-arm64-cross"; echo "aarch64-linux-gnu-gcc" > /cc ;; \
    esac \
    && apt-get update && apt-get install -y --no-install-recommends $pkg && rm -rf /var/lib/apt/lists/*
COPY --from=src /klipper/klippy/chelper /chelper
RUN cd /chelper && srcs=$(sed -n "/^SOURCE_FILES = \[/,/\]/p" __init__.py \
      | tr -d "[],'" | sed 's/SOURCE_FILES =//') \
    && $(cat /cc) -Wall -g -O2 -shared -fPIC -flto -fwhole-program -fno-use-linker-plugin -o c_helper.so $srcs \
    # klippy rebuilds the library when any source is newer than it (and the container has no compiler).
    && touch c_helper.so

FROM python:${PYTHON}-slim-bookworm
LABEL org.opencontainers.image.source=https://github.com/ruckc/uckprint \
      org.opencontainers.image.description="Klipper host (klippy) for uckprint's Klipper driver"
COPY --from=src /klipper /klipper
COPY --from=chelper /chelper/c_helper.so /klipper/klippy/chelper/c_helper.so
COPY --from=deps /deps /opt/klippy-deps
COPY --from=src --chown=10001:10001 /dirs/ /
ENV PYTHONPATH=/opt/klippy-deps PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
USER 10001:10001
VOLUME ["/printer_data/config", "/printer_data/gcodes", "/run/klipper"]
# Logs go to stderr (docker logs). The serial device needs the host's dialout group (compose: group_add "20").
CMD ["python", "/klipper/klippy/klippy.py", "/printer_data/config/printer.cfg", "-a", "/run/klipper/klippy.sock"]
