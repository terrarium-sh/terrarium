# One fully-static `terra` binary embeds a minimal Terra guest kernel and
# trusted AOT device components.
#
# musl C toolchain is provided by zig (scripts/toolchain/zig-musl-*), so no cross-gcc need
# be installed.

CARGO ?= cargo
CARGO_LOCKED := $(CARGO) --locked
KEEP_GOING ?= 0
TEST_FLAGS := $(if $(filter 1,$(KEEP_GOING)),--no-fail-fast)
CHECK_FAILURE = $(if $(filter 1,$(KEEP_GOING)),status=1,exit $$?)
COMPONENT_TOOLCHAIN := $(shell sed -n 's/^channel = "\(.*\)"/\1/p' components/rust-toolchain.toml)
WASM_TOOLS_VERSION := 1.264.0
KANI_VERSION := 0.69.0
CARGO_FUZZ_VERSION := 0.13.2
CARGO_AUDIT_VERSION := 0.23.0
WIT_BINDGEN_VERSION := 0.64.1
ZIG_VERSION := 0.17.1
# Host CPU, and therefore guest CPU: a box runs on the same hardware the host
# does, so the kernel, rootfs, and agent are built for $(ARCH). Darwin's `uname
# -m` calls it `arm64`; the guest naming (Linux kernel, Alpine) is `aarch64`.
ARCH ?= $(shell uname -m | sed 's/^arm64$$/aarch64/')
MUSL := $(ARCH)-unknown-linux-musl
NATIVE := $(ARCH)-unknown-linux-gnu
# `ARCH` names the Linux guest. `TERRA_TARGET` names the native host executable
# and the Wasmtime AOT artifacts it embeds. Linux keeps the static-musl release
# default; macOS and Windows pass their native Rust target explicitly.
TERRA_TARGET ?= $(MUSL)
# `mke2fs` runs while producing the guest image, so it targets the Linux build
# machine rather than the guest. This lets an x86_64 Linux builder prepare the
# aarch64 guest payload used by macOS and Windows ARM64 releases.
BUILD_ARCH ?= $(shell uname -m | sed 's/^arm64$$/aarch64/')
MKE2FS_CC_x86_64 := scripts/toolchain/zig-musl-cc
MKE2FS_CC_aarch64 := scripts/toolchain/zig-musl-cc-aarch64
MKE2FS_CC := $(MKE2FS_CC_$(BUILD_ARCH))
BUILD := build
DIST := dist
SOURCE_DIST := $(BUILD)/terra-source.tar.gz
ALPINE_SOURCE_DIST := $(BUILD)/alpine-corresponding-source.tar.gz

# Versions, source pins and sha256s of everything baked into the binary
# — the guest kernel, e2fsprogs, Bubblewrap, libcap, Alpine rootfs and doas. Kept in its own file
# so a bump is a reviewable diff of provenance and nothing else; the recipes that
# consume it are below. Needs $(ARCH), hence included here.
# NOTE: the CI cache key hashes this file — keep it listed there.
include pins.mk

KERNEL_GZ := $(BUILD)/vmlinux.gz
# terra embeds the kernel and boot disk packed as chunked LZ4: the kernel then
# decodes in a few milliseconds per boot, and the boot disk is read in place.
# The marked vmlinux.gz stays the kernel build's artifact, so the kernel cache and
# its input hash do not depend on the embedded format.
KERNEL_IMAGE := $(BUILD)/vmlinux.tlz4
PACKED_IMAGE_INPUTS := crates/terra-protocol/src/packed_image.rs crates/terra-protocol/src/guest_image.rs \
	crates/terra-protocol/src/kernel_abi.rs crates/terra-protocol/examples/pack-guest-image.rs
PACK_GUEST_IMAGE := $(CARGO_LOCKED) run -p terra-protocol --features packed-image --example pack-guest-image --
E2FSPROGS_SRC := $(BUILD)/e2fsprogs-$(E2FSPROGS_VERSION)
MKE2FS := $(BUILD)/mke2fs
RESIZE2FS := $(BUILD)/resize2fs
DEBUGFS := $(BUILD)/debugfs
BWRAP := $(BUILD)/bwrap-$(ARCH)
SOCKET_PROBE := $(BUILD)/socket-probe
BWRAP_CC := $(MKE2FS_CC_$(ARCH))
LINUX_BWRAP_ASSET := $(if $(findstring -linux-,$(TERRA_TARGET)),$(BWRAP),)
BUBBLEWRAP_SRC := vendor/bubblewrap
BUBBLEWRAP_SOURCES := $(addprefix $(BUBBLEWRAP_SRC)/,bubblewrap.c bind-mount.c network.c utils.c chroot_realpath.c safe_openat.c)
BUBBLEWRAP_HEADERS := $(wildcard $(BUBBLEWRAP_SRC)/*.h)
BUBBLEWRAP_CONFIG := $(BUILD)/bubblewrap-$(ARCH)-config
LIBCAP_TARBALL := $(BUILD)/libcap-$(LIBCAP_VERSION).tar.xz

# The guest root filesystem is prebaked here, at build time, on Linux — where we
# have mke2fs and user namespaces — and shipped inside the binary as bytes. That
# is what makes terra host-portable: creating a box is `write image; set_len`,
# with no filesystem tooling on the host at all. The guest (always Alpine Linux)
# grows the fs to the configured size on first boot.
ROOTFS_TREE := $(BUILD)/rootfs-tree
ROOTFS_IDENTITY_INPUTS := crates/terra-protocol/src/guest_root.rs crates/terra-protocol/examples/guest-identity.rs
ROOTFS_IMG := $(BUILD)/rootfs.img.gz
VOLUME_IMG := $(BUILD)/volume.img.gz
# The smallest image mke2fs gives a journal: below 2048 blocks it makes none.
VOLUME_IMG_MIB := 8
# Big enough for the base tree, small enough to ship; the guest resizes up.
ROOTFS_IMG_MIB := 16
# resize2fs copies inodes-per-group into every group it adds, so a grown image keeps
# the tiny baked one's ratio. -N counts the whole image, one group while under 128 MiB.
GUEST_IMG_INODES_PER_GROUP := 8192
# The resize inode reserves descriptors for only 1024x the baked size, and resize2fs aborts
# growing past it ("Illegal doubly indirect block"); without one it moves blocks instead.
GUEST_IMG_MKE2FS_FLAGS := -t ext4 -b 4096 -N $(GUEST_IMG_INODES_PER_GROUP) -O ^resize_inode
# Every mount reads each orphan file block on its own, so the default 32 cost 6 ms a boot.
# Without an orphan file, deleting many files takes a third longer.
GUEST_IMG_MKE2FS_FLAGS += -E orphan_file_size=2

# A recipe that dies partway through — Ctrl-C, ENOSPC, the OOM killer — must not
# leave its target behind. Three of the guest images below are written straight
# to `$@` by a `gzip` redirect, so without this a truncated `rootfs.img.gz` sits
# there newer than its prerequisites, `make` calls it up to date, and the next
# build embeds it via `include_bytes!` and ships a guest that cannot boot. The
# kernel recipe already wrote through a `.tmp`; this covers the rest, and every
# recipe added later, for one line.
.DELETE_ON_ERROR:

.DEFAULT_GOAL := build

COMPONENTS := block agent vsock-frontend share mem boot vmm interrupt-controller
COMPONENT_TARGETS := $(addprefix component-,$(COMPONENTS))
COMPONENT_AOT_TARGETS := $(addsuffix -aot,$(COMPONENT_TARGETS))
COMPONENT_MANIFEST := components/Cargo.toml
COMPONENT_WASM_DIR := components/target/wasm-components/release

.PHONY: $(COMPONENT_TARGETS) $(COMPONENT_AOT_TARGETS) policy policy-check verify-source verify-host-components guest-assets check-guest-assets host-build host-dist source-dist verify-wit verify-dependency-boundaries verify-platform build verify verify-components verify-workspace dist man skill kernel-abi kani clean test-component-boot test-platform-native-vm test-component-vmm test-install check-zig check-bubblewrap

# Pin changes invalidate every embedded guest payload.
PINS := $(ARCH) $(KERNEL_VERSION) $(KERNEL_SHA256) $(E2FSPROGS_VERSION) $(E2FSPROGS_SHA256) \
        $(ALPINE_VERSION) $(ALPINE_SHA256) $(DOAS_SHA256) $(DOAS_SHIM_SHA256) \
        $(GUEST_IMG_MKE2FS_FLAGS)
PIN_STAMP := $(BUILD)/.pins

.PHONY: FORCE
FORCE:
$(PIN_STAMP): FORCE
	@mkdir -p $(BUILD)
	@echo '$(PINS)' | cmp -s - $@ || { echo '$(PINS)' > $@; echo "pins changed -> guest images will rebuild"; }

KERNEL_ARCH_x86_64 := x86
KERNEL_ARCH_aarch64 := arm64
KERNEL_ARCH := $(KERNEL_ARCH_$(ARCH))
KERNEL_TARBALL := $(BUILD)/linux-$(KERNEL_VERSION).tar.xz
KERNEL_SOURCE := $(BUILD)/linux-$(KERNEL_VERSION)
KERNEL_OUTPUT := $(BUILD)/kernel-$(ARCH)
KERNEL_FRAGMENTS := kernel/terra.config kernel/$(ARCH).config
KERNEL_PATCHES := $(sort $(wildcard kernel/patches/*.patch))
KERNEL_OVERLAY := $(shell find kernel/overlay -type f | sort)
KERNEL_PACKAGING_INPUTS := crates/terra-protocol/src/guest_image.rs crates/terra-protocol/src/kernel_abi.rs \
	crates/terra-protocol/examples/package-kernel.rs
KERNEL_INPUTS := $(BUILD)/.kernel-inputs
KERNEL_PATCH_STAMP := $(KERNEL_SOURCE)/.terra-patches
KERNEL_JOBS ?= $(shell nproc)
KERNEL_CC_x86_64 := gcc
KERNEL_CC_aarch64 := $(if $(filter aarch64,$(BUILD_ARCH)),gcc,aarch64-linux-gnu-gcc)
KERNEL_CC ?= $(KERNEL_CC_$(ARCH))
KERNEL_CROSS_aarch64 := $(if $(filter aarch64,$(BUILD_ARCH)),,aarch64-linux-gnu-)
KERNEL_MAKE := scripts/kernel/kernel-container.sh $(MAKE) --no-print-directory -C $(KERNEL_SOURCE) O=$(abspath $(KERNEL_OUTPUT)) \
	ARCH=$(KERNEL_ARCH) CC="$(KERNEL_CC)" CROSS_COMPILE=$(KERNEL_CROSS_$(ARCH)) KBUILD_BUILD_USER=terra KBUILD_BUILD_HOST=terra \
	KBUILD_BUILD_VERSION=1 KBUILD_BUILD_TIMESTAMP='2026-09-09 00:00:00 UTC'
KERNEL_BINARY_x86_64 := vmlinux
KERNEL_BINARY_aarch64 := arch/arm64/boot/Image
KERNEL_BINARY := $(KERNEL_BINARY_$(ARCH))

$(KERNEL_INPUTS): FORCE
	@mkdir -p $(BUILD)
	@{ echo '$(ARCH) $(KERNEL_VERSION) $(KERNEL_SHA256)'; printf '%s\n' $(KERNEL_PATCHES) $(KERNEL_OVERLAY); cat $(KERNEL_FRAGMENTS) $(KERNEL_PATCHES) $(KERNEL_OVERLAY) kernel/Containerfile scripts/kernel/kernel-container.sh $(KERNEL_PACKAGING_INPUTS) | sha256sum; } > $@.tmp
	@cmp -s $@.tmp $@ || cp $@.tmp $@
	@rm -f $@.tmp

ifneq ($(strip $(KERNEL_ARCHIVE_URL)),)
KERNEL_ARCHIVE := $(BUILD)/kernel-download-$(ARCH)-$(KERNEL_ARCHIVE_SHA256).tar.gz
$(KERNEL_ARCHIVE):
	mkdir -p $(BUILD)
	curl -fsSL '$(KERNEL_ARCHIVE_URL)' -o $@.tmp
	echo '$(KERNEL_ARCHIVE_SHA256)  $@.tmp' | sha256sum -c -
	mv $@.tmp $@
endif

ifneq ($(strip $(KERNEL_ARCHIVE)),)
ifeq ($(strip $(KERNEL_ARCHIVE_SHA256)),)
$(error KERNEL_ARCHIVE_SHA256 is required for a prebuilt kernel)
endif
$(KERNEL_GZ): $(KERNEL_ARCHIVE) $(KERNEL_INPUTS) $(KERNEL_PACKAGING_INPUTS) scripts/kernel/kernel-artifact.py scripts/kernel/check-kernel-config.py
	python3 scripts/kernel/kernel-artifact.py import $(KERNEL_ARCHIVE) $(KERNEL_ARCHIVE_SHA256) $(KERNEL_INPUTS) $(BUILD)/vmlinux $(KERNEL_OUTPUT)/.config
	python3 scripts/kernel/check-kernel-config.py $(KERNEL_OUTPUT)/.config $(KERNEL_FRAGMENTS)
else
$(KERNEL_TARBALL):
	mkdir -p $(BUILD)
	curl -fsSL $(KERNEL_URL) -o $@.tmp
	echo '$(KERNEL_SHA256)  $@.tmp' | sha256sum -c -
	mv $@.tmp $@

$(KERNEL_PATCH_STAMP): $(KERNEL_TARBALL) $(KERNEL_INPUTS)
	echo '$(KERNEL_SHA256)  $(KERNEL_TARBALL)' | sha256sum -c -
	rm -rf $(KERNEL_SOURCE) $(KERNEL_OUTPUT)
	tar -xf $(KERNEL_TARBALL) -C $(BUILD)
	set -e; for patch in $(abspath $(KERNEL_PATCHES)); do git apply --directory=$(KERNEL_SOURCE) --check $$patch && git apply --directory=$(KERNEL_SOURCE) $$patch; done
	cp -a kernel/overlay/. $(KERNEL_SOURCE)/
	sha256sum $(KERNEL_PATCHES) $(KERNEL_OVERLAY) > $@

$(KERNEL_OUTPUT)/.config: $(KERNEL_PATCH_STAMP) $(KERNEL_INPUTS) $(KERNEL_FRAGMENTS)
	mkdir -p $(KERNEL_OUTPUT)
	cat $(KERNEL_FRAGMENTS) > $(KERNEL_OUTPUT)/seed.config
	$(KERNEL_MAKE) KCONFIG_ALLCONFIG=$(abspath $(KERNEL_OUTPUT)/seed.config) allnoconfig
	python3 scripts/kernel/check-kernel-config.py $@ $(KERNEL_FRAGMENTS)

$(KERNEL_GZ): $(KERNEL_OUTPUT)/.config $(KERNEL_INPUTS) $(KERNEL_PACKAGING_INPUTS) scripts/kernel/check-kernel-config.py
	python3 scripts/kernel/check-kernel-config.py $(KERNEL_OUTPUT)/.config $(KERNEL_FRAGMENTS)
	$(KERNEL_MAKE) -j$(KERNEL_JOBS) $(notdir $(KERNEL_BINARY))
	scripts/kernel/kernel-container.sh $(if $(filter x86_64,$(ARCH)),objcopy --strip-all,cp) $(KERNEL_OUTPUT)/$(KERNEL_BINARY) $(BUILD)/vmlinux
	$(CARGO_LOCKED) run -p terra-protocol --example package-kernel -- $(BUILD)/vmlinux $@.tmp
	mv $@.tmp $@
endif

.PHONY: kernel kernel-export
kernel: $(KERNEL_GZ)
kernel-export: $(KERNEL_GZ)
	python3 scripts/kernel/kernel-artifact.py export $(KERNEL_GZ) $(KERNEL_OUTPUT)/.config $(KERNEL_INPUTS) $(BUILD)/terra-kernel-$(ARCH).tar.gz
	sha256sum $(BUILD)/terra-kernel-$(ARCH).tar.gz > $(BUILD)/terra-kernel-$(ARCH).tar.gz.sha256

$(KERNEL_IMAGE): $(KERNEL_GZ) $(PACKED_IMAGE_INPUTS)
	$(PACK_GUEST_IMAGE) kernel $< $@

## Static mke2fs — a *build-time* tool only: it bakes the prebaked images below.
## It is not shipped in the binary; the guest grows those images with resize2fs.
$(MKE2FS): $(PIN_STAMP)
	$(MAKE) check-zig
	mkdir -p $(BUILD)
	@echo "$(E2FSPROGS_SHA256)  $(BUILD)/e2fsprogs.tar.gz" | sha256sum -c - >/dev/null 2>&1 || ( \
		set -e; \
		curl -fsSL --connect-timeout 20 --retry 3 "$(E2FSPROGS_URL)" -o $(BUILD)/e2fsprogs.tar.gz.tmp \
			|| curl -fsSL --connect-timeout 20 --retry 3 "$(E2FSPROGS_FALLBACK_URL)" -o $(BUILD)/e2fsprogs.tar.gz.tmp; \
		echo "$(E2FSPROGS_SHA256)  $(BUILD)/e2fsprogs.tar.gz.tmp" | sha256sum -c -; \
		mv $(BUILD)/e2fsprogs.tar.gz.tmp $(BUILD)/e2fsprogs.tar.gz; \
	)
	rm -rf $(E2FSPROGS_SRC)
	tar -xzf $(BUILD)/e2fsprogs.tar.gz -C $(BUILD)
	cd $(E2FSPROGS_SRC) && CC=$(abspath $(MKE2FS_CC)) ./configure \
		--host=$(BUILD_ARCH)-linux-musl --disable-nls --disable-uuidd --disable-fuse2fs \
		--disable-e2initrd-helper --disable-testio-debug LDFLAGS="-static" >/dev/null
	CC=$(abspath $(MKE2FS_CC)) $(MAKE) -C $(E2FSPROGS_SRC) libs
	CC=$(abspath $(MKE2FS_CC)) $(MAKE) -C $(E2FSPROGS_SRC)/misc mke2fs
	cp $(E2FSPROGS_SRC)/misc/mke2fs $(MKE2FS)
	strip $(MKE2FS)

$(BUBBLEWRAP_SOURCES) $(BUBBLEWRAP_SRC)/meson.build:
	@echo 'missing Bubblewrap sources; run git submodule update --init --recursive' >&2
	@exit 1

check-bubblewrap: $(BUBBLEWRAP_SRC)/meson.build
	@test "$$(sed -n "s/^  version : '\([^']*\)',/\1/p" $(BUBBLEWRAP_SRC)/meson.build | head -n 1)" = '$(BUBBLEWRAP_VERSION)' || { echo 'Bubblewrap version differs from pins.mk; update its version and submodule together' >&2; exit 1; }
	@if test -e $(BUBBLEWRAP_SRC)/.git; then test "$$(git -C $(BUBBLEWRAP_SRC) rev-parse HEAD)" = '$(BUBBLEWRAP_COMMIT)' || { echo 'Bubblewrap commit differs from pins.mk; run git submodule update --init --recursive or update the pin' >&2; exit 1; }; fi

$(LIBCAP_TARBALL): pins.mk
	mkdir -p $(BUILD)
	curl -fsSL '$(LIBCAP_URL)' -o $@.tmp
	echo '$(LIBCAP_SHA256)  $@.tmp' | sha256sum -c -
	mv $@.tmp $@

$(BWRAP): $(BUBBLEWRAP_SOURCES) $(BUBBLEWRAP_HEADERS) $(BUBBLEWRAP_SRC)/meson.build $(LIBCAP_TARBALL) pins.mk Makefile scripts/toolchain/zig-musl-cc scripts/toolchain/zig-musl-cc-aarch64 scripts/toolchain/zig-musl-ar | check-bubblewrap
	$(MAKE) check-zig
	echo '$(LIBCAP_SHA256)  $(LIBCAP_TARBALL)' | sha256sum -c -
	rm -rf $(BUBBLEWRAP_CONFIG) $(BUILD)/libcap-$(ARCH)-src
	mkdir -p $(BUBBLEWRAP_CONFIG) $(BUILD)/libcap-$(ARCH)-src
	tar -xf $(LIBCAP_TARBALL) --strip-components=1 -C $(BUILD)/libcap-$(ARCH)-src
	$(MAKE) -C $(BUILD)/libcap-$(ARCH)-src/libcap libcap.a CC=$(abspath $(BWRAP_CC)) BUILD_CC=cc AR=$(abspath scripts/toolchain/zig-musl-ar) RANLIB='zig ranlib' SHARED=no PTHREADS=no USE_GPERF=no COPTS='-O2 -fstack-protector-strong -D_FORTIFY_SOURCE=2'
	printf '#define PACKAGE_STRING "bubblewrap $(BUBBLEWRAP_VERSION)"\n' > $(BUBBLEWRAP_CONFIG)/config.h
	$(BWRAP_CC) -static-pie -fPIE -fstack-protector-strong -D_FORTIFY_SOURCE=2 -Wno-unused-command-line-argument -s -O2 -D_GNU_SOURCE \
		-I$(BUBBLEWRAP_CONFIG) \
		-I$(BUILD)/libcap-$(ARCH)-src/libcap/include -I$(BUILD)/libcap-$(ARCH)-src/libcap/include/uapi \
		$(BUBBLEWRAP_SOURCES) \
		$(BUILD)/libcap-$(ARCH)-src/libcap/libcap.a -o $@.tmp
	mv $@.tmp $@

## debugfs sets the workload's ownership on the packed image; it runs only on the build host.
$(DEBUGFS): $(MKE2FS)
	CC=$(abspath $(MKE2FS_CC)) $(MAKE) -C $(E2FSPROGS_SRC)/debugfs debugfs
	cp $(E2FSPROGS_SRC)/debugfs/debugfs $@
	strip $@

# resize2fs runs inside the guest; cross builds must not reuse the host mke2fs binary's tree.
ifeq ($(ARCH),$(BUILD_ARCH))
$(RESIZE2FS): $(MKE2FS)
	CC=$(abspath $(MKE2FS_CC)) $(MAKE) -C $(E2FSPROGS_SRC)/resize resize2fs
	cp $(E2FSPROGS_SRC)/resize/resize2fs $@
	strip $@
else
GUEST_E2FSPROGS_SRC := $(BUILD)/e2fsprogs-guest-$(ARCH)
$(RESIZE2FS): $(MKE2FS)
	mkdir -p $(GUEST_E2FSPROGS_SRC)
	tar -xzf $(BUILD)/e2fsprogs.tar.gz --strip-components=1 -C $(GUEST_E2FSPROGS_SRC)
	cd $(GUEST_E2FSPROGS_SRC) && CC=$(abspath $(MKE2FS_CC_$(ARCH))) AR=$(abspath scripts/toolchain/zig-musl-ar) ./configure \
		--host=$(ARCH)-linux-musl --disable-nls --disable-uuidd --disable-fuse2fs \
		--disable-e2initrd-helper --disable-testio-debug LDFLAGS="-static -s" >/dev/null
	$(MAKE) -C $(GUEST_E2FSPROGS_SRC) libs
	$(MAKE) -C $(GUEST_E2FSPROGS_SRC)/resize resize2fs
	cp $(GUEST_E2FSPROGS_SRC)/resize/resize2fs $@
endif

## Prebaked guest root filesystem, gzipped into the binary. Built root-owned via
## a user namespace, with a pinned 4 KiB block size (mke2fs would otherwise pick
## 1 KiB for an image this small, and the block size cannot change on resize).
##
## If `unshare` here dies with "write failed /proc/self/uid_map: Operation not
## permitted", the host restricts unprivileged user namespaces: Ubuntu 24.04 and
## derivatives ship kernel.apparmor_restrict_unprivileged_userns=1, which lets
## the namespace be created but leaves no capabilities in it. `sudo sysctl -w
## kernel.apparmor_restrict_unprivileged_userns=0` is the fix; CI does the same.
## fakeroot is not an alternative — $(MKE2FS) is static, so there is no dynamic
## linker for its LD_PRELOAD to hook.
$(ROOTFS_IMG): $(MKE2FS) $(DEBUGFS) $(PIN_STAMP) $(ROOTFS_IDENTITY_INPUTS)
	mkdir -p $(ROOTFS_TREE)
	curl -fsSL $(ALPINE_URL) -o $(BUILD)/alpine-minirootfs.tar.gz
	echo "$(ALPINE_SHA256)  $(BUILD)/alpine-minirootfs.tar.gz" | sha256sum -c -
	# -p keeps the archive's modes (notably /tmp's 1777); without it tar applies
	# the caller's umask and a non-root workload cannot write /tmp.
	rm -rf $(ROOTFS_TREE) && mkdir -p $(ROOTFS_TREE)
	tar -p --no-same-owner -xzf $(BUILD)/alpine-minirootfs.tar.gz -C $(ROOTFS_TREE)
	# doas (setuid) + the sudo shim; -p keeps the setuid bit, and building the
	# image in a user namespace makes it setuid *root*.
	curl -fsSL $(ALPINE_PKG_URL)/$(DOAS_APK) -o $(BUILD)/$(DOAS_APK)
	echo "$(DOAS_SHA256)  $(BUILD)/$(DOAS_APK)" | sha256sum -c -
	curl -fsSL $(ALPINE_PKG_URL)/$(DOAS_SHIM_APK) -o $(BUILD)/$(DOAS_SHIM_APK)
	echo "$(DOAS_SHIM_SHA256)  $(BUILD)/$(DOAS_SHIM_APK)" | sha256sum -c -
	tar -pxzf $(BUILD)/$(DOAS_APK) -C $(ROOTFS_TREE) usr etc
	tar -pxzf $(BUILD)/$(DOAS_SHIM_APK) -C $(ROOTFS_TREE) usr
	$(CARGO_LOCKED) run -p terra-protocol --example guest-identity -- $(ROOTFS_TREE) $(BUILD)/rootfs-owners.debugfs
	rm -f $(BUILD)/rootfs.img
	truncate -s $(ROOTFS_IMG_MIB)M $(BUILD)/rootfs.img
	unshare -U -r $(MKE2FS) -F -q $(GUEST_IMG_MKE2FS_FLAGS) -d $(ROOTFS_TREE) $(BUILD)/rootfs.img
	# mke2fs -d in the namespace can only own files as root; debugfs hands the workload its home.
	$(DEBUGFS) -w -f $(BUILD)/rootfs-owners.debugfs $(BUILD)/rootfs.img >/dev/null
	gzip -9 -c $(BUILD)/rootfs.img > $(ROOTFS_IMG)

## Prebaked *empty* filesystem for scratch volumes. Volumes are prebaked so a
## host with no mkfs can still create one.
$(VOLUME_IMG): $(MKE2FS) $(PIN_STAMP)
	rm -f $(BUILD)/volume.img
	truncate -s $(VOLUME_IMG_MIB)M $(BUILD)/volume.img
	$(MKE2FS) -F -q $(GUEST_IMG_MKE2FS_FLAGS) $(BUILD)/volume.img
	gzip -9 -c $(BUILD)/volume.img > $(VOLUME_IMG)

## Guest agent binary. Cargo decides whether the binary changed; FORCE keeps its
## dependency graph checked without rebaking the boot image unnecessarily.
AGENT_BIN := target/$(MUSL)/release/terra-agent
$(AGENT_BIN): FORCE
	$(CARGO_LOCKED) build --release -p terra-agent --target $(MUSL)

$(SOCKET_PROBE): crates/terra/tests/assets/socket_probe.c $(PIN_STAMP) Makefile scripts/toolchain/zig-musl-cc scripts/toolchain/zig-musl-cc-aarch64
	$(MAKE) check-zig
	$(MKE2FS_CC_$(ARCH)) -static -s -O2 -std=c11 -pthread $< -o $@

# Built-in drivers let the kernel boot directly from this small read-only disk.
BOOT_TREE := $(BUILD)/boot-tree
BOOT_IMAGE := $(BUILD)/boot.img.tlz4
BOOT_IMG_MIB := 3
$(BOOT_IMAGE): $(MKE2FS) $(RESIZE2FS) $(AGENT_BIN) $(PIN_STAMP) Makefile $(PACKED_IMAGE_INPUTS)
	rm -rf $(BOOT_TREE)
	# /dev is where the kernel auto-mounts devtmpfs (CONFIG_DEVTMPFS_MOUNT), which
	# is what gives init a console and the disk nodes; /proc, /sys and /mnt are
	# mounted over by the agent. They must exist: the root is read-only.
	mkdir -p $(BOOT_TREE)/dev $(BOOT_TREE)/proc $(BOOT_TREE)/sys $(BOOT_TREE)/mnt
	install -m 755 $(AGENT_BIN) $(BOOT_TREE)/terra-agent
	install -m 755 $(RESIZE2FS) $(BOOT_TREE)/terra-resize2fs
	rm -f $(BUILD)/boot.img
	truncate -s $(BOOT_IMG_MIB)M $(BUILD)/boot.img
	unshare -U -r $(MKE2FS) -F -q -t ext4 -b 4096 -m 0 -O ^has_journal -d $(BOOT_TREE) $(BUILD)/boot.img
	$(PACK_GUEST_IMAGE) boot $(BUILD)/boot.img $@

## Build the static terra binary (embeds vmlinux, prebaked images, and trusted
## component artifacts).
build: $(COMPONENT_AOT_TARGETS) $(KERNEL_IMAGE) $(ROOTFS_IMG) $(VOLUME_IMG) $(BOOT_IMAGE) $(BWRAP) $(SOCKET_PROBE)
	$(CARGO_LOCKED) build --release -p terra --target $(TERRA_TARGET)

# Guest payloads are produced on Linux and then embedded by each native host
# build. This keeps macOS and Windows releases free of host mkfs/container
# tooling while preserving one architecture-specific Linux guest per executable.
guest-assets: $(KERNEL_IMAGE) $(ROOTFS_IMG) $(VOLUME_IMG) $(BOOT_IMAGE) $(BWRAP) $(SOCKET_PROBE)

# A host build receives these architecture-matched files from a Linux guest
# build. Check them as inputs so a fresh macOS checkout never tries to rebuild
# the guest kernel, rootfs, or Linux agent because artifact mtimes changed.
check-guest-assets:
	@for asset in $(KERNEL_IMAGE) $(ROOTFS_IMG) $(VOLUME_IMG) $(BOOT_IMAGE) $(LINUX_BWRAP_ASSET) $(SOCKET_PROBE); do test -s $$asset || { echo "missing staged guest asset: $$asset" >&2; exit 1; }; done

host-build: check-guest-assets $(COMPONENT_AOT_TARGETS)
	$(CARGO_LOCKED) build --release -p terra --target $(TERRA_TARGET)

## Regenerate the checked-in syscall allowlist for $(TERRA_TARGET) by scanning one binary
## per sandboxed role; `policy-check` fails instead when the checked-in file differs. The
## components are inputs here, not rebuilt: a host build already produced them. The role
## binaries use the static relocation model, so library calls are direct instead of through
## function pointers the analysis would have to chase; the shipped binary stays a static PIE.
POLICY_BUILD := target/$(TERRA_TARGET)/policy
policy policy-check: check-guest-assets
	@for aot in $(COMPONENTS:%=$(BUILD)/terra-%-component.cwasm); do test -s $$aot || { echo "missing component: $$aot; run make host-build" >&2; exit 1; }; done
	$(CARGO_LOCKED) --config 'target.$(TERRA_TARGET).rustflags = ["-C", "relocation-model=static"]' \
		build --profile policy -p terra --target $(TERRA_TARGET) --bin terra \
		--example role-supervisor --example role-vm --example role-network
	$(CARGO_LOCKED) run --target $(MUSL) -p terra-sandbox --features generator --bin seccomp-policy -- \
		--target $(TERRA_TARGET) \
		--supervisor $(POLICY_BUILD)/examples/role-supervisor \
		--vm $(POLICY_BUILD)/examples/role-vm \
		--network $(POLICY_BUILD)/examples/role-network \
		--executable $(POLICY_BUILD)/terra $(if $(filter policy-check,$@),--check)

test-component-vmm: dist
	TERRA_BIN=$(abspath $(DIST)/terra) $(CARGO_LOCKED) test $(TEST_FLAGS) -p terra --test boot --test memory -- --ignored

## Components use their pinned nightly wasm toolchain in their own workspace,
## then the trusted native compiler produces each embedded AOT blob.
BLOCK_COMPONENT_AOT := $(BUILD)/terra-block-component.cwasm
verify-wit:
	python3 scripts/checks/check-wit-links.py

## Prove every crate's harnesses into one log, then check it: every run and harness verified with
## each `kani::cover!` satisfied (Kani only reports an unsatisfied one), and the gate record holds.
## `cargo kani` takes no `--locked`, and `cargo --locked kani` does not pass it on, so a locked
## `cargo metadata` refuses a stale lockfile first. The terra crate embeds the guest assets and
## component artifacts, so proving it needs them built.
KANI_LOG := $(BUILD)/kani.log
KANI_RUN = { $(CARGO) kani $(1) 2>&1 || echo "kani failed"; } | tee -a $(KANI_LOG)
kani: check-guest-assets $(COMPONENT_AOT_TARGETS)
	mkdir -p $(BUILD) && : > $(KANI_LOG)
	$(CARGO_LOCKED) metadata --format-version 1 > /dev/null
	$(CARGO_LOCKED) metadata --format-version 1 --manifest-path $(COMPONENT_MANIFEST) > /dev/null
	$(call KANI_RUN,-p terra-platform -Z stubbing)
	$(call KANI_RUN,-p terra-hypervisor -Z stubbing)
	$(call KANI_RUN,-p terra-protocol --features packed-image -Z stubbing)
	$(call KANI_RUN,-p terra-runtime --lib -Z stubbing)
	$(call KANI_RUN,-p terra --lib)
	$(call KANI_RUN,-p terra-agent --lib)
	$(call KANI_RUN,--manifest-path $(COMPONENT_MANIFEST) -p terra-share-component -p terra-block-component \
		-p terra-interrupt-controller-component -p terra-device-transport)
	python3 -B scripts/checks/check-boundary-gates.py $(KANI_LOG)

$(COMPONENT_TARGETS): verify-wit

$(filter-out component-agent,$(COMPONENT_TARGETS)): component-%:
	RUSTUP_TOOLCHAIN=$(COMPONENT_TOOLCHAIN) $(CARGO_LOCKED) build --release --target wasm32-unknown-unknown --manifest-path $(COMPONENT_MANIFEST) -p terra-$*-component
	mkdir -p $(COMPONENT_WASM_DIR)
	wasm-tools component new components/target/wasm32-unknown-unknown/release/terra_$(subst -,_,$*)_component.wasm -o $(COMPONENT_WASM_DIR)/terra_$(subst -,_,$*)_component.wasm
	wasm-tools validate --features cm-async $(COMPONENT_WASM_DIR)/terra_$(subst -,_,$*)_component.wasm

component-agent: verify-wit
	RUSTUP_TOOLCHAIN=$(COMPONENT_TOOLCHAIN) $(CARGO_LOCKED) build --release --target wasm32-wasip3 --manifest-path $(COMPONENT_MANIFEST) -p terra-agent-component
	mkdir -p $(COMPONENT_WASM_DIR)
	cp components/target/wasm32-wasip3/release/terra_agent_component.wasm $(COMPONENT_WASM_DIR)/terra_agent_component.wasm
	wasm-tools validate --features cm-async $(COMPONENT_WASM_DIR)/terra_agent_component.wasm

$(COMPONENT_AOT_TARGETS): component-%-aot: component-%
	mkdir -p $(BUILD)
	$(CARGO_LOCKED) run --target $(TERRA_TARGET) -p terra-runtime --features compiler --example precompile-component -- $(COMPONENT_WASM_DIR)/terra_$(subst -,_,$*)_component.wasm $(BUILD)/terra-$*-component.cwasm

test-component-boot: $(COMPONENT_AOT_TARGETS) $(KERNEL_IMAGE) $(ROOTFS_IMG) $(BOOT_IMAGE)
	$(CARGO_LOCKED) test $(TEST_FLAGS) -p terra-runtime --lib -- --ignored --nocapture

# Cargo runs a target runner with the tested package's directory as its working
# directory, so the runner path must be absolute.
test-platform-native-vm:
	CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER="sh $(abspath scripts/toolchain/run-macos-vm-test)" $(CARGO_LOCKED) test $(TEST_FLAGS) -p terra-hypervisor --test native_vm -- --ignored --test-threads=1 --nocapture
ifeq ($(shell uname -s),Darwin)
	CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER="sh $(abspath scripts/toolchain/run-macos-vm-test)" $(CARGO_LOCKED) test $(TEST_FLAGS) -p terra-hypervisor --lib cpu_power_cycles_preserve_the_handle_until_teardown -- --ignored --nocapture
endif
ifeq ($(ARCH),x86_64)
	$(CARGO_LOCKED) test $(TEST_FLAGS) -p terra-hypervisor --lib cpuid_matches_the_fixed_vcpu_count -- --ignored --nocapture
endif

.PHONY: test-http3
test-http3:
	$(CARGO_LOCKED) test --manifest-path crates/terra/tests/assets/http3_probe/Cargo.toml
	$(CARGO_LOCKED) clippy --all-targets --manifest-path crates/terra/tests/assets/http3_probe/Cargo.toml -- -D warnings
	python3 scripts/bench/bench-http3.py --terra dist/terra --runs 1 --mib 1 --output build/http3-test/report.json

## Format check, lints, and the test suite. Generating the man pages is
## `man`'s job, not this one's — a test that writes to the working tree is a
## surprise nobody wants from `cargo test`. The boot suite is separate:
## `make dist && TERRA_BIN=$PWD/dist/terra cargo test -p terra --test boot -- --ignored`
## (needs /dev/kvm).
verify:
	$(MAKE) $(if $(filter 1,$(KEEP_GOING)),--keep-going) verify-components verify-workspace

verify-source:
	@status=0; \
	$(MAKE) verify-wit || $(CHECK_FAILURE); \
	$(MAKE) verify-dependency-boundaries || $(CHECK_FAILURE); \
	python3 -B scripts/pins/check-tool-versions.py || $(CHECK_FAILURE); \
	python3 -B scripts/bench/bench-vmm.py --help >/dev/null || $(CHECK_FAILURE); \
	python3 -B scripts/bench/bench-network.py --help >/dev/null || $(CHECK_FAILURE); \
	python3 -B scripts/kernel/test-kernel-tools.py || $(CHECK_FAILURE); \
	python3 -B scripts/kernel/test-kernel-vsock.py || $(CHECK_FAILURE); \
	python3 -B scripts/sources/test-vendor-sources.py || $(CHECK_FAILURE); \
	python3 -B scripts/sources/test-alpine-sources.py || $(CHECK_FAILURE); \
	python3 -B scripts/pins/test-pin-updates.py || $(CHECK_FAILURE); \
	python3 -B scripts/kernel/check-vsock-abi.py || $(CHECK_FAILURE); \
	python3 -B scripts/checks/test-native-gates.py || $(CHECK_FAILURE); \
	python3 -B scripts/docs/render-agent-skill.py --check || $(CHECK_FAILURE); \
	scripts/checks/test-install.sh || $(CHECK_FAILURE); \
	$(CARGO) fmt --all -- --check || $(CHECK_FAILURE); \
	$(CARGO) fmt --manifest-path fuzz/Cargo.toml -- --check || $(CHECK_FAILURE); \
	RUSTUP_TOOLCHAIN=$(COMPONENT_TOOLCHAIN) $(CARGO) fmt --manifest-path $(COMPONENT_MANIFEST) -- --check || $(CHECK_FAILURE); \
	exit $$status

verify-workspace:
	@status=0; \
	$(MAKE) verify-source || $(CHECK_FAILURE); \
	$(MAKE) verify-platform || $(CHECK_FAILURE); \
	$(CARGO_LOCKED) clippy --workspace --all-targets --target $(MUSL) -- -D warnings || $(CHECK_FAILURE); \
	$(CARGO_LOCKED) clippy -p terra-sandbox --features generator --all-targets --target $(MUSL) -- -D warnings || $(CHECK_FAILURE); \
	$(CARGO_LOCKED) clippy -p terra-protocol --features packed-image,futures-io --all-targets --target $(MUSL) -- -D warnings || $(CHECK_FAILURE); \
	$(CARGO_LOCKED) clippy --manifest-path fuzz/Cargo.toml --all-targets -- -D warnings || $(CHECK_FAILURE); \
	$(CARGO_LOCKED) doc --workspace --no-deps --document-private-items --target $(MUSL) || $(CHECK_FAILURE); \
	$(CARGO_LOCKED) test $(TEST_FLAGS) --workspace --target $(MUSL) || $(CHECK_FAILURE); \
	$(CARGO_LOCKED) test $(TEST_FLAGS) -p terra-sandbox --features generator --lib --target $(MUSL) || $(CHECK_FAILURE); \
	$(CARGO_LOCKED) test $(TEST_FLAGS) -p terra-protocol --features futures-io --lib --target $(MUSL) || $(CHECK_FAILURE); \
	exit $$status

verify-dependency-boundaries:
	python3 -B scripts/checks/check-dependency-boundaries.py

verify-platform:
	$(CARGO_LOCKED) test $(TEST_FLAGS) -p terra-platform -p terra-hypervisor --target $(MUSL)

test-install:
	scripts/checks/test-install.sh

verify-components: $(COMPONENT_AOT_TARGETS) $(KERNEL_IMAGE) $(ROOTFS_IMG) $(VOLUME_IMG) $(BOOT_IMAGE) $(BWRAP) $(SOCKET_PROBE)
verify-host-components: check-guest-assets $(COMPONENT_AOT_TARGETS)

verify-components verify-host-components:
	@status=0; \
	python3 -B scripts/checks/check-component-authority.py || $(CHECK_FAILURE); \
	RUSTUP_TOOLCHAIN=$(COMPONENT_TOOLCHAIN) $(CARGO) fmt --manifest-path $(COMPONENT_MANIFEST) -- --check || $(CHECK_FAILURE); \
	RUSTUP_TOOLCHAIN=$(COMPONENT_TOOLCHAIN) $(CARGO_LOCKED) clippy --workspace --exclude terra-agent-component --target wasm32-unknown-unknown --manifest-path $(COMPONENT_MANIFEST) -- -D warnings || $(CHECK_FAILURE); \
	RUSTUP_TOOLCHAIN=$(COMPONENT_TOOLCHAIN) $(CARGO_LOCKED) clippy -p terra-agent-component --target wasm32-wasip3 --manifest-path $(COMPONENT_MANIFEST) -- -D warnings || $(CHECK_FAILURE); \
	RUSTUP_TOOLCHAIN=$(COMPONENT_TOOLCHAIN) $(CARGO_LOCKED) clippy --workspace --all-targets --target $(NATIVE) --manifest-path $(COMPONENT_MANIFEST) -- -D warnings || $(CHECK_FAILURE); \
	RUSTUP_TOOLCHAIN=$(COMPONENT_TOOLCHAIN) $(CARGO_LOCKED) test $(TEST_FLAGS) --workspace --target $(NATIVE) --manifest-path $(COMPONENT_MANIFEST) || $(CHECK_FAILURE); \
	exit $$status

check-zig:
	@test "$$(zig version)" = "$(ZIG_VERSION)" || { echo "need Zig $(ZIG_VERSION), found $$(zig version)" >&2; exit 1; }

## Regenerate man pages from the clap CLI. Rendering lives in
## crates/terra/examples/gen-docs.rs so clap_mangen stays a dev-dependency,
## out of the release build's dependency graph.
man:
	$(CARGO_LOCKED) run -p terra --example gen-docs --target $(TERRA_TARGET)

## Render the kernel ABI header from terra-protocol; its tests fail while the committed copy is stale.
kernel-abi:
	$(CARGO_LOCKED) run -q -p terra-protocol --example render-kernel-abi > kernel/overlay/include/linux/terra_abi.h.tmp
	mv kernel/overlay/include/linux/terra_abi.h.tmp kernel/overlay/include/linux/terra_abi.h

## Render the agent skill (skills/terra-box/SKILL.md) from packaging/agent-skill.md
## and the docs it includes. verify-source fails while the committed copy is stale.
skill:
	python3 -B scripts/docs/render-agent-skill.py

## Assemble dist/terra — the single fully-static, portable binary.
dist: build

host-dist: host-build

# `man` compiles terra, which embeds what the prerequisites build, so it is no
# prerequisite itself: `make -j` would run them side by side.
dist host-dist:
	$(MAKE) man
	mkdir -p $(DIST)
	mkdir -p $(DIST)/LICENSES
	# install, not cp: it unlinks first, so a still-running VM holding the old
	# binary (ETXTBSY) never blocks a rebuild.
	install -m 755 target/$(TERRA_TARGET)/release/terra $(DIST)/terra
	install -m 644 LICENSE NOTICE $(DIST)
	install -m 755 packaging/install.sh $(DIST)/install.sh
	install -m 644 packaging/licenses/GPL-2.0.txt packaging/licenses/applevisor-MIT.txt packaging/licenses/uds_windows-MIT.txt packaging/licenses/uds_windows-THIRDPARTYNOTICES.txt packaging/licenses/bubblewrap-LGPL-2.1.txt packaging/licenses/libcap-License.txt packaging/licenses/seccompiler-BSD-3-Clause.txt packaging/licenses/syscalls-BSD-2-Clause.txt $(DIST)/LICENSES
	cp -R packaging/man $(DIST)
	@echo "assembled $(DIST)/terra for $(TERRA_TARGET)"

## Source inputs for third-party programs embedded in a release. The release
## workflow publishes this archive beside the platform archives.
$(ALPINE_SOURCE_DIST): $(ROOTFS_IMG) scripts/sources/alpine-sources.sh
	scripts/sources/alpine-sources.sh

source-dist: $(KERNEL_TARBALL) $(MKE2FS) $(ROOTFS_IMG) $(ALPINE_SOURCE_DIST) $(LIBCAP_TARBALL) | check-bubblewrap
	git archive --format=tar --prefix=terrarium/ HEAD > $(BUILD)/terra-source.tar
	git -C $(BUBBLEWRAP_SRC) archive --format=tar --prefix=terrarium/$(BUBBLEWRAP_SRC)/ $(BUBBLEWRAP_COMMIT) > $(BUILD)/bubblewrap-source.tar
	tar --concatenate --file=$(BUILD)/terra-source.tar $(BUILD)/bubblewrap-source.tar
	tar --append --file=$(BUILD)/terra-source.tar --transform='s|^$(BUILD)/|terrarium/$(BUILD)/|' $(KERNEL_TARBALL) $(BUILD)/e2fsprogs.tar.gz $(ALPINE_SOURCE_DIST) $(BUILD)/alpine-minirootfs.tar.gz $(BUILD)/$(DOAS_APK) $(BUILD)/$(DOAS_SHIM_APK) $(LIBCAP_TARBALL)
	gzip -9nc $(BUILD)/terra-source.tar > $(SOURCE_DIST)
	rm -f $(BUILD)/terra-source.tar $(BUILD)/bubblewrap-source.tar

clean:
	$(CARGO) clean
	rm -rf $(DIST) $(BUILD)
