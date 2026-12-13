"""Launch the selected stdio profile without exposing unrelated credentials."""
import faulthandler
from pathlib import Path
import sys

# Native capture faults can terminate Python before tool telemetry completes.
# Keep fatal thread stacks on the existing stderr sink, never on MCP stdout.
try:
    faulthandler.enable(file=sys.stderr, all_threads=True)
except (OSError, RuntimeError, ValueError):
    pass  # Diagnostics must not prevent startup when stderr is unavailable.

# Bind discovery to this checkout, not an unrelated editable install.
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from home_mcp_gateway.launcher import main

if __name__ == "__main__":
    main()
