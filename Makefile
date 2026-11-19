# OPi-CP2AA top-level Makefile
# All Rust builds run inside docker/Dockerfile.cross so the host only needs Docker + ssh.

TARGET      ?= aarch64-unknown-linux-gnu
BOARD_IP    ?= 192.168.50.1
BOARD_USER  ?= root
SSH_OPTS    ?= -o IPQoS=0x00 -o ConnectTimeout=5 -o StrictHostKeyChecking=accept-new
CROSS_IMAGE ?= opi-cp2aa-cross:latest
IMAGE_BUILDER ?= opi-cp2aa-armbian:latest
ANDROID_IMAGE ?= opi-cp2aa-android:latest

DOCKER_RUN = docker run --rm -t \
	-v "$(CURDIR)":/work -w /work \
	-v opi-cp2aa-cargo-registry:/usr/local/cargo/registry \
	-v opi-cp2aa-target:/work/target \
	$(CROSS_IMAGE)

BIN_DIR = target/$(TARGET)/release

.PHONY: all cross-image android-image build-daemon build-companion test check lint fmt build-image deploy-ota ssh logs clean

all: check test build-daemon

cross-image:
	docker build -t $(CROSS_IMAGE) -f docker/Dockerfile.cross docker

check: cross-image
	$(DOCKER_RUN) cargo check --workspace --all-targets

test: cross-image
	$(DOCKER_RUN) cargo test --workspace

lint: cross-image
	$(DOCKER_RUN) sh -c "cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings"

fmt: cross-image
	$(DOCKER_RUN) cargo fmt --all

## Cross-compile cp2aa-daemon + cp2aa-ctl for the Orange Pi Zero 2 (glibc 2.36 = Debian bookworm)
build-daemon: cross-image
	$(DOCKER_RUN) sh -c "cargo zigbuild --release --target $(TARGET).2.36 -p cp2aa-daemon && \
		mkdir -p dist && cp $(BIN_DIR)/cp2aa-daemon $(BIN_DIR)/cp2aa-ctl dist/"
	@ls -l dist/

android-image:
	docker build -t $(ANDROID_IMAGE) -f docker/Dockerfile.android docker

## Build the Android Companion APK into dist/cp2aa-companion.apk inside docker/Dockerfile.android
build-companion: android-image
	docker run --rm -t -v "$(CURDIR)":/work -w /work/android-companion \
		-v opi-cp2aa-gradle-cache:/root/.gradle $(ANDROID_IMAGE) bash -c '\
		set -e; mkdir -p /work/dist; \
		if [ -f release.keystore ]; then \
			gradle --no-daemon testReleaseUnitTest assembleRelease && \
			cp app/build/outputs/apk/release/app-release.apk /work/dist/cp2aa-companion.apk; \
		else \
			gradle --no-daemon testDebugUnitTest assembleDebug && \
			cp app/build/outputs/apk/debug/app-debug.apk /work/dist/cp2aa-companion.apk; \
		fi'
	@ls -lh dist/cp2aa-companion.apk

## Full Armbian SD-card image (bookworm minimal, current 6.12 sunxi64) with our overlay + daemon baked in
build-image: build-daemon
	docker build -t $(IMAGE_BUILDER) -f docker/Dockerfile.armbian docker
	docker run --rm -t --privileged -e COLUMNS=160 -e CONTAINER_COMPAT=yes \
		-v "$(CURDIR)":/work -v opi-cp2aa-armbian-cache:/armbian/cache \
		-v /dev:/tmp/dev:ro \
		$(IMAGE_BUILDER) /work/os-image/build.sh
	@ls -l dist/*.img* 2>/dev/null || true

## Push a freshly built daemon over Wi-Fi (192.168.50.1) or desk USB-C (BOARD_IP=192.168.66.1)
deploy-ota: build-daemon
	ssh $(SSH_OPTS) $(BOARD_USER)@$(BOARD_IP) mkdir -p /data/ota/upload
	scp $(SSH_OPTS) dist/cp2aa-daemon dist/cp2aa-ctl $(BOARD_USER)@$(BOARD_IP):/data/ota/upload/
	ssh $(SSH_OPTS) $(BOARD_USER)@$(BOARD_IP) '\
		set -e; \
		/usr/local/sbin/cp2aa-ota-install /data/ota/upload/cp2aa-daemon /data/ota/upload/cp2aa-ctl; \
		rm -rf /data/ota/upload; \
		systemctl restart cp2aa-daemon; sleep 1; systemctl --no-pager -n 15 status cp2aa-daemon || true'

ssh:
	ssh $(SSH_OPTS) $(BOARD_USER)@$(BOARD_IP)

logs:
	ssh $(SSH_OPTS) $(BOARD_USER)@$(BOARD_IP) journalctl -fu cp2aa-daemon

clean:
	docker volume rm -f opi-cp2aa-target
	rm -f dist/cp2aa-daemon dist/cp2aa-daemon-v0.7.* dist/cp2aa-ctl dist/cp2aa-ctl-* \
		dist/OPi-CP2AA-v0.7.* dist/cp2aa-companion.apk dist/rom-*.log
