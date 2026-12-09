# Paths for the maintainer's laptop (Ryzen 7 7435HS, 24 GiB, Micron 512 GB
# NVMe, btrfs, Gentoo/OpenRC). Included by the root Makefile; another machine
# copies this directory and changes these.

# BIGANN files: the first 100M base vectors (range download of base.1B.u8bin),
# the public queries, big-ann ground truth (bigann-10M, bigann-100M) and the
# TEXMEX ground-truth tarball (bigann_gnd.tar.gz: 1M ... 1B).
DATA ?= $(HOME)/.work/riskann-data/bigann
BASE ?= $(DATA)/base.1B.u8bin.first100M
QUERY_FILE ?= $(DATA)/query.public.10K.u8bin
# Kept indexes (btrfs compression off, set by bench-env.sh setup).
WORK ?= $(HOME)/.work/riskann-work
RESULTS_ROOT ?= results
ENV_SCRIPT ?= scripts/hw-ryzen7435hs-micron512/bench-env.sh
