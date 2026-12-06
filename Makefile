.PHONY: help up down status stop dev build release release-watch

.DEFAULT_GOAL := help

help: ## Show this help message
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) | sort | awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-18s\033[0m %s\n", $$1, $$2}'

up: ## Start all services in the background
	@docker compose up -d

down: ## Stop and remove containers, volumes, and locally built images
	@docker compose down -v --rmi local

status: ## Show the status of running services
	@docker compose ps

stop: ## Stop running services without removing them
	@docker compose stop

dev: ## Starts the development server
	@npm run tauri dev

build: ## Builds the application for release
	@npm run tauri build

release: ## Runs the release workflow on GitHub against main
	@gh workflow run release.yml --ref main
	@sleep 3
	@gh run list --workflow release.yml --limit 1

release-watch: ## Follows the latest release run until it finishes
	@gh run watch $$(gh run list --workflow release.yml --limit 1 --json databaseId -q '.[0].databaseId')
