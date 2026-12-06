#!/usr/bin/env fish

# Avoid loading this file more than once
if test "$__MCFLY_LOADED" != "loaded"
  set -g __MCFLY_LOADED "loaded"

  # If this is an interactive shell
  if status is-interactive
    # Note: we only use the history file for the session when this file was sourced.
    # Would have to reset this before calling mcfly if you want commands from another session later.
    if not set -q MCFLY_HISTFILE
      set -gx MCFLY_HISTFILE (set -q XDG_DATA_HOME; and echo $XDG_DATA_HOME; or echo $HOME/.local/share)/fish/(set -q fish_history; and echo $fish_history; or echo fish)_history
    end
    if not test -r "$MCFLY_HISTFILE"
      echo "McFly: $MCFLY_HISTFILE does not exist or is not readable. Please fix this or set MCFLY_HISTFILE to something else before using McFly." >&2
      exit 1
    end

    # MCFLY_SESSION_ID is used by McFly internally to keep track of the commands from a particular terminal session.
    set -gx MCFLY_SESSION_ID (dd if=/dev/urandom bs=256 count=1 2>/dev/null | env LC_ALL=C tr -dc 'a-zA-Z0-9' | head -c 24)

    # Find the binary
    set -q MCFLY_PATH; or set -l MCFLY_PATH (command -v mcfly)
    if test -z "$MCFLY_PATH"; or test "$MCFLY_PATH" = "mcfly not found"
      echo "Cannot find the mcfly binary, please make sure that mcfly is in your path before sourcing mcfly.fish"
      exit 1
    end
    # We don't need a MCFLY_HISTORY file because we can get the last command in fish_postexec.
    set -gx MCFLY_HISTORY /dev/null
    set -g __MCFLY_CMD $MCFLY_PATH --mcfly_history $MCFLY_HISTORY --history_format fish

    function __mcfly_save_old_pwd -d 'Save PWD before running command' -e fish_preexec
      set -g __MCFLY_OLD_PWD "$PWD"
    end

    function __mcfly_add_command -d 'Add run commands to McFly database' -e fish_postexec
      # Retain return code of last command before we lose it
      set -l last_status $status
      # Check for the private mode
      test -n "$fish_private_mode"; and return
      # Handle first call of this function after sourcing mcfly.fish, when the old PWD won't be set
      set -q __MCFLY_OLD_PWD; or set -g __MCFLY_OLD_PWD "$PWD"

      test -n "$MCFLY_DEBUG"; and echo mcfly.fish: Run eval $__MCFLY_CMD add --exit '$last_status' --old-dir '$__MCFLY_OLD_PWD' -- '$argv[1]'
      eval $__MCFLY_CMD add --exit '$last_status' --old-dir '$__MCFLY_OLD_PWD' -- '$argv[1]'
    end

    # McFly escapes backslashes (as \\) and newlines (as \n) in the commands it outputs.
    # Undo that into $__mcfly_unescaped, building the string directly because command
    # substitution would split it on the newlines.
    function __mcfly_unescape -d 'Undo the escaping of a command output by McFly'
      set -g __mcfly_unescaped ''
      set -l first_chunk 1
      for chunk in (string split -- '\\\\' "$argv[1]")
        test $first_chunk -eq 1; or set __mcfly_unescaped "$__mcfly_unescaped"\\
        set first_chunk 0
        set -l first_piece 1
        for piece in (string split -- '\n' "$chunk")
          test $first_piece -eq 1; or set __mcfly_unescaped "$__mcfly_unescaped"\n
          set first_piece 0
          set __mcfly_unescaped "$__mcfly_unescaped$piece"
        end
      end
    end

    # Set up key binding functions.
    function __mcfly-history-widget -d "Search command history with McFly"
      set tmpdir $TMPDIR
      if test -z "$tmpdir"
        set tmpdir /tmp
      end
      set -l mcfly_output (mktemp "$tmpdir/mcfly.output.XXXXXXXX")
      eval $__MCFLY_CMD search -o '$mcfly_output' -- (commandline | string escape)

      # Interpret commandline/run requests from McFly
      set -l mode; set -l commandline
      while read -l line
        if string match -q 'mode *' -- "$line"
          set mode (string sub -s 6 -- "$line")
        else if string match -q 'commandline *' -- "$line"
          set -l payload (string sub -s 13 -- "$line")
          __mcfly_unescape "$payload"
          set commandline "$__mcfly_unescaped"
        else if string match -q 'delete *' -- "$line"
          set -l payload (string sub -s 8 -- "$line")
          __mcfly_unescape "$payload"
          history delete --exact --case-sensitive "$__mcfly_unescaped"
        end
      end < "$mcfly_output"
      rm -f $mcfly_output

      if test -n "$commandline"
        commandline "$commandline"
      end
      if test "$mode" = "run"
        commandline -f execute
      end
      commandline -f repaint
    end

    function mcfly_key_bindings -d "Default key bindings for McFly"
       bind \cr __mcfly-history-widget
       if bind -M insert >/dev/null 2>&1
         bind -M insert \cr __mcfly-history-widget
       end
    end

    mcfly_key_bindings
  end
end
