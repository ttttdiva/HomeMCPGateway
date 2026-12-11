from pathlib import Path
import sys
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from home_mcp_gateway import remote_http_config as _impl
if __name__ == "__main__":
    _impl.main()
else:
    sys.modules[__name__] = _impl
