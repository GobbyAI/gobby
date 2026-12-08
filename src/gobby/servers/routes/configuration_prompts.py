"""Prompt configuration routes."""

from __future__ import annotations

import logging
from typing import Any

from fastapi import APIRouter, HTTPException, Query

from gobby.prompts.models import parse_frontmatter
from gobby.servers.responses import JSONResponse
from gobby.servers.routes.configuration_context import ConfigurationRouteContext
from gobby.servers.routes.configuration_models import SavePromptOverrideRequest

logger = logging.getLogger(__name__)


def _normalize_variable_spec(spec: Any) -> dict[str, Any]:
    """Return the API shape for prompt variable metadata."""
    if spec is None:
        return {"type": "str", "required": False, "default": None}
    if isinstance(spec, dict):
        return {
            "type": spec.get("type", "str"),
            "required": spec.get("required", False),
            "default": spec.get("default"),
        }
    return {"type": "str", "required": False, "default": spec}


def register_prompt_routes(router: APIRouter, context: ConfigurationRouteContext) -> None:
    """Register prompt listing, detail, override, and revert routes."""

    @router.get("/prompts")
    async def list_prompts(
        limit: int = Query(500, ge=1),
        offset: int = Query(0, ge=0),
    ) -> JSONResponse:
        """List all prompts with category, source tier, override status."""
        try:
            manager = context.get_prompt_manager()
            page_limit = min(limit, 1000)
            records = manager.list_prompts(
                project_id=context.server.services.project_id,
                enabled=True,
                limit=page_limit,
                offset=offset,
            )
            total = manager.count_prompts(
                project_id=context.server.services.project_id,
                enabled=True,
            )

            seen: dict[str, Any] = {}
            override_names: set[str] = set()

            for record in records:
                if record.scope in ("global", "project"):
                    override_names.add(record.name)
                if record.name not in seen:
                    seen[record.name] = record

            prompts = []
            for name, record in sorted(seen.items()):
                category = name.split("/")[0] if "/" in name else "general"
                has_override = name in override_names
                source = "overridden" if has_override else "bundled"

                prompts.append(
                    {
                        "path": name,
                        "description": record.description,
                        "category": category,
                        "source": source,
                        "has_override": has_override,
                    }
                )

            categories: dict[str, int] = {}
            for prompt in prompts:
                category = str(prompt["category"])
                categories[category] = categories.get(category, 0) + 1

            return JSONResponse(
                content={
                    "prompts": prompts,
                    "categories": categories,
                    "total": total,
                    "limit": page_limit,
                    "offset": offset,
                    "count": len(prompts),
                }
            )
        except Exception as e:
            logger.exception("Failed to list prompts: %s", e)
            raise HTTPException(status_code=500, detail="Internal server error") from e

    @router.get("/prompts/{path:path}")
    async def get_prompt_detail(path: str) -> JSONResponse:
        """Get prompt content and frontmatter."""
        try:
            manager = context.get_prompt_manager()

            record = manager.get_by_name(path, project_id=context.server.services.project_id)
            if not record:
                raise HTTPException(status_code=404, detail=f"Prompt '{path}' not found")

            has_override = record.scope in ("global", "project")

            bundled_content = None
            if has_override:
                bundled = manager.get_bundled(path)
                if bundled:
                    bundled_content = bundled.content

            source = "overridden" if has_override else "bundled"

            return JSONResponse(
                content={
                    "path": path,
                    "description": record.description,
                    "content": record.content,
                    "source": source,
                    "has_override": has_override,
                    "bundled_content": bundled_content,
                    "variables": {
                        name: _normalize_variable_spec(spec)
                        for name, spec in (record.variables or {}).items()
                    },
                }
            )
        except HTTPException:
            raise
        except Exception as e:
            logger.exception("Failed to get prompt: %s", e)
            raise HTTPException(status_code=500, detail="Internal server error") from e

    @router.put("/prompts/{path:path}")
    async def save_prompt_override(
        path: str,
        request: SavePromptOverrideRequest,
    ) -> JSONResponse:
        """Create/update a prompt override in the database."""
        try:
            manager = context.get_prompt_manager()
            project_id = context.server.services.project_id

            frontmatter, body = parse_frontmatter(request.content)
            stripped_body = body.strip()
            if not stripped_body:
                raise HTTPException(status_code=400, detail="Prompt content must not be empty")

            existing_override = manager.get_override(path, project_id=project_id)
            # A field the frontmatter omits keeps the override's value, else the effective one's.
            inherited = existing_override or manager.get_by_name(path, project_id=project_id)
            if "description" in frontmatter:
                description = frontmatter["description"]
            else:
                description = inherited.description if inherited else ""
            if "version" in frontmatter:
                version = str(frontmatter["version"])
            else:
                version = inherited.version if inherited else "1.0"
            if "variables" in frontmatter:
                variables = frontmatter["variables"]
            else:
                variables = inherited.variables if inherited else None

            if existing_override:
                manager.update_prompt(
                    prompt_id=existing_override.id,
                    description=description,
                    content=stripped_body,
                    version=version,
                    variables=variables,
                )
            else:
                manager.create_prompt(
                    name=path,
                    description=description,
                    content=stripped_body,
                    version=version,
                    variables=variables,
                    scope="project" if project_id else "global",
                    project_id=project_id,
                )

            return JSONResponse(content={"ok": True})
        except HTTPException:
            raise
        except Exception as e:
            logger.exception("Failed to save prompt override: %s", e)
            raise HTTPException(status_code=500, detail="Internal server error") from e

    @router.delete("/prompts/{path:path}")
    async def delete_prompt_override(path: str) -> JSONResponse:
        """Remove override (revert to bundled) by deleting the editable record."""
        try:
            manager = context.get_prompt_manager()

            if not manager.delete_override(path, project_id=context.server.services.project_id):
                raise HTTPException(status_code=404, detail=f"No override for '{path}'")

            return JSONResponse(content={"ok": True})
        except HTTPException:
            raise
        except Exception as e:
            logger.exception("Failed to delete prompt override: %s", e)
            raise HTTPException(status_code=500, detail="Internal server error") from e
