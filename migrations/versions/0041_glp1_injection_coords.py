"""glp1_injections: normalised tap coordinates for the interactive site map

Stores exact subcutaneous injection spots as normalised [0..1] coordinates inside
the selected body-map zone (abdomen, thigh, or arm) while keeping ``site`` for
coarse zone/side compatibility.

Revision ID: 0041
Revises: 0040
Create Date: 2026-12-14
"""
from typing import Sequence, Union

import sqlalchemy as sa
from alembic import op

revision: str = "0041"
down_revision: Union[str, None] = "0040"
branch_labels: Union[str, Sequence[str], None] = None
depends_on: Union[str, Sequence[str], None] = None


def upgrade() -> None:
    op.add_column("glp1_injections", sa.Column("site_x", sa.Float(), nullable=True))
    op.add_column("glp1_injections", sa.Column("site_y", sa.Float(), nullable=True))


def downgrade() -> None:
    op.drop_column("glp1_injections", "site_y")
    op.drop_column("glp1_injections", "site_x")
