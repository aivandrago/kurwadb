defmodule Kurwa.Store.IdleTest do
  # An idle node should be asleep: no shard timer and no metrics sampler that fires for nothing.
  # Both used to tick regardless - the WAL sync every 100 ms in every shard, the sampler every second -
  # and together they were most of an idle node's CPU (ADR 0002, section 9.1).
  use ExUnit.Case, async: false

  import Kurwa.TestHelpers, only: [eventually: 1]

  alias Kurwa.Config
  alias Kurwa.Store.Shard

  defp timers do
    for i <- 0..(Config.shards() - 1), do: :sys.get_state(Shard.name(i)).sync_timer
  end

  test "an idle shard has no sync armed, and a write arms one that then disarms itself" do
    eventually(fn -> Enum.all?(timers(), &is_nil/1) end)

    :ok = Kurwa.add("idle-test-#{System.unique_integer([:positive])}")
    assert Enum.count(timers(), &is_reference/1) >= 1

    # Synced within wal_sync_interval, after which nothing stays armed.
    eventually(fn -> Enum.all?(timers(), &is_nil/1) end)
  end

  test "a burst of writes to one shard arms a single sync, not one per write" do
    eventually(fn -> Enum.all?(timers(), &is_nil/1) end)
    Config.put(:wal_sync_interval, 500)

    try do
      for i <- 1..200, do: :ok = Kurwa.add("idle-burst-#{i}")
      armed = Enum.filter(timers(), &is_reference/1)
      assert length(armed) == length(Enum.uniq(armed))
      assert length(armed) <= Config.shards()
    after
      Config.delete(:wal_sync_interval)
    end
  end

  test "the metrics sampler pauses when nobody reads, and a snapshot wakes it" do
    Config.put(:metrics_idle_after, 50)

    try do
      eventually(fn -> not :sys.get_state(Kurwa.Metrics).active end)
      assert :erlang.statistics(:scheduler_wall_time) == :undefined

      _ = Kurwa.Metrics.snapshot()
      assert :sys.get_state(Kurwa.Metrics).active
      assert is_list(:erlang.statistics(:scheduler_wall_time))
    after
      Config.delete(:metrics_idle_after)
      _ = Kurwa.Metrics.snapshot()
    end
  end
end
