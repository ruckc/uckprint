# Klipper host process (klippy) for printers driven by uckprint's Klipper driver. Same Klipper version as the MCU
# firmware built in ../../Dockerfile (they must match). Built natively on the Pi by compose (see docs/deploy-pi.md).
#
# Volumes: /printer_data/config (printer.cfg, writable: SAVE_CONFIG rewrites it), /printer_data/gcodes (shared with
# uckprint: klipper_gcode_dir), /run/klipper (shared with uckprint: the API socket klippy.sock).
FROM python:3.12-slim-bookworm
ARG KLIPPER_REF=v0.14.0
ARG KLIPPER_COMMIT=c9559fa04ec6b11fb1a9a1610903546319fcf310
RUN apt-get update && apt-get install -y --no-install-recommends git ca-certificates gcc libc6-dev libffi-dev \
    && git clone --depth 1 --branch "$KLIPPER_REF" https://github.com/Klipper3d/klipper.git /klipper \
    && test "$(git -C /klipper rev-parse HEAD)" = "$KLIPPER_COMMIT" \
    && pip install --no-cache-dir -r /klipper/scripts/klippy-requirements.txt \
    # Build klippy's C helper now, so the container needs no compiler at runtime.
    && cd /klipper/klippy && python -c "import chelper; chelper.get_ffi()" && test -f chelper/c_helper.so \
    && python klippy.py --import-test \
    && apt-get purge -y gcc libc6-dev git && apt-get autoremove -y && rm -rf /var/lib/apt/lists/* /klipper/.git \
    && useradd -u 10001 -M -d /printer_data klippy \
    && mkdir -p /printer_data/config /printer_data/gcodes /run/klipper \
    && chown -R 10001:10001 /printer_data /run/klipper
USER 10001
VOLUME ["/printer_data/config", "/printer_data/gcodes", "/run/klipper"]
# Logs go to stderr (docker logs). The serial device needs the host's dialout group (compose: group_add "20").
CMD ["python", "/klipper/klippy/klippy.py", "/printer_data/config/printer.cfg", "-a", "/run/klipper/klippy.sock"]
