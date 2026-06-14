.PHONY: build translate translate-live translate-cursor shell checkpoint-status

INPUT ?= input.pdf
OUTPUT ?= output.pdf
LANG ?= pl
OCR_LANG ?= eng
PAGES ?=
PROVIDER ?= openai
PARTIAL_OUTPUT ?=
FORCE ?=
CLEAN_CHECKPOINT ?=
PARALLEL_BATCHES ?=
BATCH_SIZE ?=
CONFIG ?= /config/translator.toml
RESUME ?=

build:
	docker compose build scrollweaver-cli

translate-live:
	@if [ ! -f .env ]; then echo "Missing .env — copy .env.example and set OPENAI_API_KEY"; exit 1; fi
	@if [ ! -f config/translator.toml ]; then cp config/translator.example.toml config/translator.toml; fi
	$(MAKE) translate PROVIDER=openai CONFIG=/config/translator.toml INPUT=$(INPUT) OUTPUT=$(OUTPUT) LANG=$(LANG) OCR_LANG=$(OCR_LANG) PAGES=$(PAGES) FORCE=$(FORCE) CLEAN_CHECKPOINT=$(CLEAN_CHECKPOINT) BATCH_SIZE=$(BATCH_SIZE) PARALLEL_BATCHES=$(PARALLEL_BATCHES) RESUME=$(RESUME)

translate-cursor: build
	@if [ ! -f .env ]; then echo "Missing .env — copy .env.example and set CURSOR_API_KEY"; exit 1; fi
	@if [ ! -f config/translator.toml ]; then cp config/translator.example.toml config/translator.toml; fi
	docker compose --profile cursor up -d --force-recreate --wait cursor-openai-api
	$(MAKE) translate PROVIDER=cursor CONFIG=/config/translator.toml INPUT=$(INPUT) OUTPUT=$(OUTPUT) LANG=$(LANG) OCR_LANG=$(OCR_LANG) PAGES=$(PAGES) FORCE=$(FORCE) CLEAN_CHECKPOINT=$(CLEAN_CHECKPOINT) BATCH_SIZE=$(BATCH_SIZE) PARALLEL_BATCHES=$(PARALLEL_BATCHES) RESUME=$(RESUME)

translate:
	@if [ ! -f config/translator.toml ]; then cp config/translator.example.toml config/translator.toml; fi
	docker compose run --rm scrollweaver-cli \
		/data/$(INPUT) /data/$(OUTPUT) \
		--lang $(LANG) \
		--ocr-lang $(OCR_LANG) \
		$(if $(PAGES),--pages $(PAGES),) \
		--config $(CONFIG) \
		$(if $(PROVIDER),--provider $(PROVIDER),) \
		$(if $(filter 1 true yes,$(RESUME)),--resume,) \
		$(if $(filter 1 true yes,$(PARTIAL_OUTPUT)),--partial-output,) \
		$(if $(filter 1 true yes,$(FORCE)),--force,) \
		$(if $(filter 1 true yes,$(CLEAN_CHECKPOINT)),--clean-checkpoint,) \
		$(if $(PARALLEL_BATCHES),--parallel-batches $(PARALLEL_BATCHES),) \
		$(if $(BATCH_SIZE),--batch-size $(BATCH_SIZE),)

shell:
	docker compose run --rm scrollweaver-dev bash

checkpoint-status:
	@found=0; \
	for d in data/*.scrollweaver; do \
		if [ -f "$$d/state.json" ]; then echo "$$d"; found=1; fi; \
	done; \
	if [ "$$found" = "0" ]; then \
		echo "No checkpoints in data/"; \
	fi
