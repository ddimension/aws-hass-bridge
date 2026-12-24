"""Alexa accounts that linked the skill (docs/linking.md): pending until an HA user is assigned.

The merge/validation logic is in plain functions (no HA imports), `AccountStore` only persists.
Stored data: `{caller: {name, email, first_seen, status, user_id, label_ids}}`; `label_ids` is `None`
(= all exposed entities) or a list of label IDS. Ids survive a label rename; they are turned into
names only for the `callers` command (the bridge matches by name, `resolve_labels`). Before 0.7.1 the
store held names under `labels`; `migrate_labels` converts them on load.
"""

from __future__ import annotations

import re
import time
from typing import TYPE_CHECKING, Any

from .const import (
    DOMAIN,
    EVENT_CALLERS_UPDATED,
    ISSUE_NEW_ACCOUNT,
    STATUS_ASSIGNED,
    STATUS_PENDING,
    STORAGE_ACCOUNTS,
    STORAGE_ACCOUNTS_VERSION,
)

if TYPE_CHECKING:
    from homeassistant.core import HomeAssistant

Accounts = dict[str, dict[str, Any]]


# --- pure logic --------------------------------------------------------------------------
_UNSAFE_TEXT = re.compile(r"[\[\]()!<>`*_#|\\]")
MAX_TEXT_LEN = 64


def clean_text(value: Any) -> str | None:
    """Optional name/email from Amazon, shown in repair texts (markdown): no markup characters
    (`[]()!<>`*_#|\\`), no line breaks, spaces collapsed, at most 64 characters; None when empty."""
    if not isinstance(value, str):
        return None
    value = " ".join(_UNSAFE_TEXT.sub("", value).split())  # split() also folds newlines/tabs
    value = value[:MAX_TEXT_LEN].strip()
    return value or None


def plain_text(value: Any) -> str | None:
    """Stored name/email: single line, spaces collapsed, at most 64 characters (markup is removed only for display)."""
    if not isinstance(value, str):
        return None
    value = " ".join(value.split())[:MAX_TEXT_LEN].strip()
    return value or None


def parse_account(account: Any) -> tuple[str, str | None, str | None]:
    """Validate the `account` object of the WS command. Raises ValueError."""
    if not isinstance(account, dict):
        raise ValueError("account must be an object")
    caller = account.get("caller")
    if not isinstance(caller, str) or not caller.strip():
        raise ValueError("account.caller is required")
    return caller.strip(), plain_text(account.get("name")), plain_text(account.get("email"))


def normalize_labels(labels: Any) -> list[str] | None:
    """None or empty = all exposed entities, else a de-duplicated list of label ids."""
    if not labels:
        return None
    seen: list[str] = []
    for label in labels:
        name = str(label).strip()
        if name and name not in seen:
            seen.append(name)
    return seen or None


def upsert_pending(
    accounts: Accounts, caller: str, name: str | None, email: str | None, now: float
) -> Accounts:
    """New caller -> pending with `first_seen`; known caller -> only name/email change."""
    result = {k: dict(v) for k, v in accounts.items()}
    entry = result.get(caller)
    if entry is None:
        result[caller] = {
            "name": name,
            "email": email,
            "first_seen": now,
            "status": STATUS_PENDING,
            "user_id": None,
            "label_ids": None,
        }
        return result
    # keep what we know when the bridge sends no name/email this time
    if name is not None:
        entry["name"] = name
    if email is not None:
        entry["email"] = email
    return result


def assign(accounts: Accounts, caller: str, user_id: str, labels: Any) -> Accounts:
    if caller not in accounts:
        raise KeyError(caller)
    if not isinstance(user_id, str) or not user_id:
        raise ValueError("user_id is required")
    result = {k: dict(v) for k, v in accounts.items()}
    result[caller].update(status=STATUS_ASSIGNED, user_id=user_id, label_ids=normalize_labels(labels))
    return result


def revoke(accounts: Accounts, caller: str) -> Accounts:
    if caller not in accounts:
        raise KeyError(caller)
    result = {k: dict(v) for k, v in accounts.items()}
    result[caller].update(status=STATUS_PENDING, user_id=None)  # labels kept: restriction survives reassignment
    return result


def revoke_user(accounts: Accounts, user_id: str) -> tuple[Accounts, list[str]]:
    """Back to pending for every account assigned to `user_id` (user deleted). Returns (accounts, callers)."""
    callers = [c for c, e in accounts.items() if e.get("user_id") == user_id]
    result = accounts
    for caller in callers:
        result = revoke(result, caller)
    return result, callers


def forget(accounts: Accounts, caller: str) -> Accounts:
    if caller not in accounts:
        raise KeyError(caller)
    return {k: dict(v) for k, v in accounts.items() if k != caller}


def migrate_labels(accounts: Accounts, name_to_id: dict[str, str]) -> tuple[Accounts, bool]:
    """0.7.0 stored label NAMES under `labels`: convert to ids under `label_ids`.

    A name that no longer resolves stays in the list as is: it matches no label id, so the account sees
    nothing (resolve_labels gives []) instead of everything.
    """
    result: Accounts = {}
    changed = False
    for caller, entry in accounts.items():
        entry = dict(entry)
        if "labels" in entry:
            changed = True
            names = entry.pop("labels")
            if "label_ids" not in entry:
                entry["label_ids"] = normalize_labels([name_to_id.get(str(n).strip(), n) for n in names or []])
        entry.setdefault("label_ids", None)
        result[caller] = entry
    return result, changed


def resolve_labels(label_ids: Any, id_to_name: dict[str, str]) -> list[str] | None:
    """Stored ids -> label names for the bridge. None (= all exposed) only when no restriction is stored;
    a restriction whose labels were all deleted gives [] (= nothing), never None."""
    if not label_ids:
        return None
    return [id_to_name[i] for i in label_ids if i in id_to_name]


def assigned_view(accounts: Accounts) -> dict[str, dict[str, Any]]:
    """Assigned accounts with label ids: {caller: {user_id, label_ids, name}} (ws_callers resolves them)."""
    return {
        caller: {"user_id": e["user_id"], "label_ids": e.get("label_ids"), "name": e.get("name")}
        for caller, e in accounts.items()
        if e.get("status") == STATUS_ASSIGNED and e.get("user_id")
    }


def display_name(caller: str, entry: dict[str, Any]) -> tuple[str, str]:
    """(name, email) for texts; '?' when unknown (the caller id stands in for the name)."""
    return clean_text(entry.get("name")) or clean_text(caller) or "?", clean_text(entry.get("email")) or "?"


# --- persistence -------------------------------------------------------------------------
class AccountStore:
    """Wraps `helpers.storage.Store` (storage.py: `Store(hass, version, key)`, `async_load`, `async_save`)."""

    def __init__(self, hass: HomeAssistant) -> None:
        from homeassistant.helpers.storage import Store  # noqa: PLC0415

        self.hass = hass
        self._store = Store[Accounts](hass, STORAGE_ACCOUNTS_VERSION, STORAGE_ACCOUNTS)
        self._accounts: Accounts = {}

    async def async_load(self) -> None:
        data = await self._store.async_load()
        accounts = data if isinstance(data, dict) else {}
        accounts, changed = migrate_labels(accounts, label_name_map(self.hass))
        self._accounts = accounts
        if changed:
            await self._store.async_save(accounts)

    async def async_remove(self) -> None:
        """Delete the storage file (config entry removed)."""
        self._accounts = {}
        await self._store.async_remove()

    async def _async_set(self, accounts: Accounts) -> None:
        self._accounts = accounts
        await self._store.async_save(accounts)

    async def async_upsert_pending(self, caller: str, name: str | None, email: str | None) -> None:
        new = upsert_pending(self._accounts, caller, name, email, time.time())
        if new != self._accounts:
            await self._async_set(new)

    async def async_assign(self, caller: str, user_id: str, labels: Any) -> None:
        await self._async_set(assign(self._accounts, caller, user_id, labels))

    async def async_revoke(self, caller: str) -> None:
        await self._async_set(revoke(self._accounts, caller))

    async def async_revoke_user(self, user_id: str) -> list[str]:
        new, callers = revoke_user(self._accounts, user_id)
        if callers:
            await self._async_set(new)
        return callers

    async def async_forget(self, caller: str) -> None:
        await self._async_set(forget(self._accounts, caller))

    def assigned(self) -> dict[str, dict[str, Any]]:
        return assigned_view(self._accounts)

    def all(self) -> Accounts:
        return self._accounts


# --- HA glue -----------------------------------------------------------------------------
def get_store(hass: HomeAssistant) -> AccountStore | None:
    return hass.data.get(DOMAIN, {}).get("accounts")


def fire_updated(hass: HomeAssistant) -> None:
    """The bridge subscribes and reloads `aws_hass_bridge/callers` (docs/linking.md)."""
    hass.bus.async_fire(EVENT_CALLERS_UPDATED)


def sync_issue(hass: HomeAssistant, caller: str, entry: dict[str, Any]) -> None:
    """Pending -> repair issue (create/refresh), assigned -> no issue.

    issue_registry.py:326-340 async_create_issue (replaces an existing issue); async_delete_issue
    at :402 is a no-op for unknown issues. The flow is created by repairs/issue_handler.py with
    `data` = issue.data and calls our repairs.py `async_create_fix_flow`.
    """
    from homeassistant.helpers import issue_registry as ir  # noqa: PLC0415

    issue_id = f"account_{caller}"
    if entry.get("status") != STATUS_PENDING:
        ir.async_delete_issue(hass, DOMAIN, issue_id)
        return
    name, email = display_name(caller, entry)
    ir.async_create_issue(
        hass,
        DOMAIN,
        issue_id,
        is_fixable=True,
        severity=ir.IssueSeverity.WARNING,
        translation_key=ISSUE_NEW_ACCOUNT,
        translation_placeholders={"name": name, "email": email},
        data={"caller": caller},
    )


def sync_all_issues(hass: HomeAssistant, store: AccountStore) -> None:
    for caller, entry in store.all().items():
        sync_issue(hass, caller, entry)


async def user_options(hass: HomeAssistant) -> list[dict[str, str]]:
    """Active, non-system HA users as SelectSelector options (auth/__init__.py `async_get_users`)."""
    users = await hass.auth.async_get_users()
    return [
        {"value": u.id, "label": u.name or u.id}
        for u in users
        if u.is_active and not u.system_generated
    ]


def label_name_map(hass: HomeAssistant) -> dict[str, str]:
    """{label name: label id} of the label registry (for the 0.7.0 migration)."""
    from homeassistant.helpers import label_registry as lr  # noqa: PLC0415

    return {label.name: label.label_id for label in lr.async_get(hass).labels.values()}


def label_id_map(hass: HomeAssistant) -> dict[str, str]:
    """{label id: label name}."""
    from homeassistant.helpers import label_registry as lr  # noqa: PLC0415

    return {label.label_id: label.name for label in lr.async_get(hass).labels.values()}


def existing_label_ids(hass: HomeAssistant, label_ids: Any) -> list[str]:
    """Stored ids that still exist (LabelSelector default)."""
    known = label_id_map(hass)
    return [i for i in label_ids or [] if i in known]


def delete_issue(hass: HomeAssistant, caller: str) -> None:
    from homeassistant.helpers import issue_registry as ir  # noqa: PLC0415

    ir.async_delete_issue(hass, DOMAIN, f"account_{caller}")


async def async_assigned_for_bridge(hass: HomeAssistant, store: AccountStore) -> dict[str, dict[str, Any]]:
    """`callers` result: assigned accounts whose HA user exists and is active, labels as names."""
    names = label_id_map(hass)
    result: dict[str, dict[str, Any]] = {}
    for caller, e in store.assigned().items():
        user = await hass.auth.async_get_user(e["user_id"])
        if user is None or not user.is_active:
            continue
        result[caller] = {
            "user_id": e["user_id"], "labels": resolve_labels(e.get("label_ids"), names), "name": e.get("name"),
        }
    return result
