Fixed the flaky Runway Board resume test: the second simulated Resume click
sometimes landed after the button enabled in the DOM but before React Native
Web's press responder received the new `disabled` flag, so the click was
swallowed and no write followed. The lane control now records the enable flip
in its own parent effect, which always runs after the responder's child
effect, exposing a `resume-armed` test ID; the test issues its single
post-refresh click only once that signal proves the click will register.
