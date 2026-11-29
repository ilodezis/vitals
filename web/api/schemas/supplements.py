"""Pydantic schemas for the Supplements API (/api/v1/supplements)."""
from __future__ import annotations

from datetime import date
from typing import Literal, Optional

from pydantic import BaseModel, ConfigDict
from pydantic.alias_generators import to_camel


class CamelModel(BaseModel):
    model_config = ConfigDict(
        alias_generator=to_camel,
        populate_by_name=True,
    )


class SupplementItem(CamelModel):
    id: int
    name: str
    key: str
    dose: Optional[str] = None
    timing: Optional[str] = None
    timing_slot: Optional[str] = None
    timing_bucket: Optional[str] = None
    evidence: Optional[str] = None
    active: bool = True
    contraindications: Optional[str] = None
    contra: Optional[str] = None
    note: Optional[str] = None
    # Start of the current stretch of taking it (null when not taken now), and
    # when the last stretch ended (null while one is running).
    since: Optional[date] = None
    stopped_on: Optional[date] = None


class SupplementGroup(CamelModel):
    key: str
    label: str
    sub: str = ""
    tone: str = ""
    items: list[SupplementItem] = []


class SupplementAlertItem(CamelModel):
    id: int
    domain: str
    severity: str
    alert_key: str
    message: str
    created_at: Optional[str] = None


class SupplementsView(CamelModel):
    groups: list[SupplementGroup]
    active: list[SupplementItem] = []
    archived: list[SupplementItem] = []
    active_count: int
    total_count: int
    alerts: list[SupplementAlertItem] = []


class SupplementCreate(CamelModel):
    name: str
    key: Optional[str] = None
    dose: Optional[str] = None
    timing: Optional[str] = None
    evidence: Optional[str] = None
    active: bool = True
    contraindications: Optional[str] = None
    note: Optional[str] = None
    override: bool = False


class SupplementUpdate(CamelModel):
    name: Optional[str] = None
    key: Optional[str] = None
    dose: Optional[str] = None
    timing: Optional[str] = None
    evidence: Optional[str] = None
    active: Optional[bool] = None
    contraindications: Optional[str] = None
    note: Optional[str] = None
    override: bool = False


class SupplementToggle(CamelModel):
    active: bool
    override: bool = False


class SupplementCreated(BaseModel):
    id: int


class SupplementRemoved(BaseModel):
    # "archived": it was taken at some point, so it was switched off and its
    # intake history kept; "deleted": never taken, gone from the catalog.
    result: Literal["deleted", "archived"]
