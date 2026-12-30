from ._compat import _BaseEventLoopPolicy as __BasePolicy
from ._rloop import __version__ as __version__
from ._ssl import create_ssl_context as create_ssl_context
from .loop import RLoop


def new_event_loop() -> RLoop:
    return RLoop()


class EventLoopPolicy(__BasePolicy):
    def _loop_factory(self) -> RLoop:
        return new_event_loop()
