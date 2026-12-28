using System.Data;
using System.Globalization;
using Npgsql;
using NpgsqlTypes;

if (args.Length != 2)
{
    Console.Error.WriteLine("Usage: NpgsqlDriver HOST PORT");
    return 2;
}

try
{
    var settings = new NpgsqlConnectionStringBuilder
    {
        Host = args[0],
        Port = int.Parse(args[1], CultureInfo.InvariantCulture),
        Username = Environment.GetEnvironmentVariable("PGUSER") ?? "postgres",
        Database = "postgres",
        ApplicationName = "npgsql-driver",
        SslMode = SslMode.Disable,
        MaxPoolSize = 1,
        Timeout = 5,
        CommandTimeout = 10
    };
    using var source = NpgsqlDataSource.Create(settings.ConnectionString);
    int backend;
    using (var connection = source.OpenConnection())
    {
        backend = connection.ProcessID;
        TestPrepared(connection);
        TestBatch(connection);
        Execute(connection, "DROP TABLE IF EXISTS npgsql_driver_items");
        Execute(connection, """
            CREATE TABLE npgsql_driver_items (
                id integer PRIMARY KEY,
                token uuid NOT NULL,
                amount numeric(12,3) NOT NULL,
                payload bytea NOT NULL,
                note text
            )
            """);
        TestDescription(connection);
        TestCopy(connection);
        TestSavepoint(connection);
        Execute(connection, "SET application_name = 'changed while leased'");
        Equal("changed while leased", Scalar<string>(connection, "SHOW application_name"), "session setting");
    }
    using (var connection = source.OpenConnection())
    {
        Equal(backend, connection.ProcessID, "pool reused the backend");
        Equal("npgsql-driver", Scalar<string>(connection, "SHOW application_name"), "pool restored startup state");
        Equal(3L, Scalar<long>(connection, "SELECT count(*) FROM npgsql_driver_items"), "pool reopened committed rows");
        Execute(connection, "DROP TABLE npgsql_driver_items");
    }
    Console.WriteLine("pool reused backend and reset session");
    return 0;
}
catch (Exception error)
{
    Console.Error.WriteLine(error);
    return 1;
}

static void TestPrepared(NpgsqlConnection connection)
{
    var token = Guid.Parse("00112233-4455-6677-8899-aabbccddeeff");
    using var command = new NpgsqlCommand(
        "SELECT $1::integer + 1, $2::numeric(12,3), $3::uuid, $4::integer[], $5::text",
        connection);
    command.Parameters.Add(new NpgsqlParameter { NpgsqlDbType = NpgsqlDbType.Integer, Value = 41 });
    command.Parameters.Add(new NpgsqlParameter { NpgsqlDbType = NpgsqlDbType.Numeric, Value = -123.125m });
    command.Parameters.Add(new NpgsqlParameter { NpgsqlDbType = NpgsqlDbType.Uuid, Value = token });
    command.Parameters.Add(new NpgsqlParameter { NpgsqlDbType = NpgsqlDbType.Array | NpgsqlDbType.Integer, Value = new[] { 4, -2, 8 } });
    command.Parameters.Add(new NpgsqlParameter { NpgsqlDbType = NpgsqlDbType.Text, Value = "café" });
    command.Prepare();

    foreach (var value in new[] { 41, -7 })
    {
        command.Parameters[0].Value = value;
        command.Parameters[4].Value = value == 41 ? "café" : DBNull.Value;
        using var reader = command.ExecuteReader();
        Equal(true, reader.Read(), "prepared row present");
        Equal(value + 1, reader.GetInt32(0), "prepared integer");
        Equal(-123.125m, reader.GetDecimal(1), "prepared numeric");
        Equal(token, reader.GetGuid(2), "prepared UUID");
        Equal("4,-2,8", string.Join(",", reader.GetFieldValue<int[]>(3)), "prepared array");
        Equal(value == -7, reader.IsDBNull(4), "prepared null bitmap");
        if (value == 41)
            Equal("café", reader.GetString(4), "prepared UTF-8");
        Equal(false, reader.Read(), "only one prepared row");
    }
    Console.WriteLine("prepared binary values and nullable rebind");
}

static void TestBatch(NpgsqlConnection connection)
{
    using var batch = new NpgsqlBatch(connection);
    batch.BatchCommands.Add(new NpgsqlBatchCommand("SELECT 17::bigint"));
    batch.BatchCommands.Add(new NpgsqlBatchCommand("SELECT NULL::text, 'next'::text"));
    using var reader = batch.ExecuteReader();
    Equal(true, reader.Read(), "first batch row");
    Equal(17L, reader.GetInt64(0), "first batch value");
    Equal(true, reader.NextResult(), "second batch result");
    Equal(true, reader.Read(), "second batch row");
    Equal(true, reader.IsDBNull(0), "batch null");
    Equal("next", reader.GetString(1), "second batch value");
    Equal(false, reader.NextResult(), "end of batch");
    Console.WriteLine("batch result boundaries");
}

static void TestDescription(NpgsqlConnection connection)
{
    using var command = new NpgsqlCommand("SELECT id, token AS identity, note FROM npgsql_driver_items", connection);
    using var reader = command.ExecuteReader(CommandBehavior.SchemaOnly);
    Equal(3, reader.FieldCount, "described column count");
    Equal("id", reader.GetName(0), "column name");
    Equal(typeof(int), reader.GetFieldType(0), "integer CLR type");
    Equal("identity", reader.GetName(1), "column alias");
    Equal(typeof(Guid), reader.GetFieldType(1), "UUID CLR type");
    Equal(typeof(string), reader.GetFieldType(2), "text CLR type");
    Equal(false, reader.Read(), "schema-only reader has no rows");
    Console.WriteLine("schema-only column names and types");
}

static void TestCopy(NpgsqlConnection connection)
{
    const string import = "COPY npgsql_driver_items FROM STDIN (FORMAT binary)";
    var token = Guid.Parse("01234567-89ab-cdef-0123-456789abcdef");
    using (var writer = connection.BeginBinaryImport(import))
    {
        writer.StartRow();
        writer.Write(10, NpgsqlDbType.Integer);
        writer.Write(token, NpgsqlDbType.Uuid);
        writer.Write(125.375m, NpgsqlDbType.Numeric);
        writer.Write(new byte[] { 0, 127, 255 }, NpgsqlDbType.Bytea);
        writer.WriteNull();
        writer.StartRow();
        writer.Write(11, NpgsqlDbType.Integer);
        writer.Write(token, NpgsqlDbType.Uuid);
        writer.Write(-0.125m, NpgsqlDbType.Numeric);
        writer.Write(Array.Empty<byte>(), NpgsqlDbType.Bytea);
        writer.Write("", NpgsqlDbType.Text);
        Equal(2UL, writer.Complete(), "confirmed COPY rows");
    }
    using (var writer = connection.BeginBinaryImport(import))
    {
        writer.StartRow();
        writer.Write(13, NpgsqlDbType.Integer);
        writer.Write(token, NpgsqlDbType.Uuid);
        writer.Write(1m, NpgsqlDbType.Numeric);
        writer.Write(Array.Empty<byte>(), NpgsqlDbType.Bytea);
        writer.Write("discarded", NpgsqlDbType.Text);
    }
    using (var reader = connection.BeginBinaryExport(
        "COPY (SELECT * FROM npgsql_driver_items ORDER BY id) TO STDOUT (FORMAT binary)"))
    {
        foreach (var id in new[] { 10, 11 })
        {
            Equal(5, reader.StartRow(), "binary COPY width");
            Equal(id, reader.Read<int>(NpgsqlDbType.Integer), "copied key");
            Equal(token, reader.Read<Guid>(NpgsqlDbType.Uuid), "copied UUID");
            Equal(id == 10 ? 125.375m : -0.125m, reader.Read<decimal>(NpgsqlDbType.Numeric), "copied numeric");
            Equal(id == 10 ? "007FFF" : "", Convert.ToHexString(reader.Read<byte[]>(NpgsqlDbType.Bytea)), "copied bytes");
            Equal(id == 10, reader.IsNull, "copied null flag");
            if (id == 10)
                reader.Skip();
            else
                Equal("", reader.Read<string>(NpgsqlDbType.Text), "copied empty text");
        }
        Equal(-1, reader.StartRow(), "COPY end without canceled import");
    }
    using (var empty = connection.BeginBinaryExport(
        "COPY (SELECT id FROM npgsql_driver_items WHERE id < 0) TO STDOUT (FORMAT binary)"))
    {
        Equal(-1, empty.StartRow(), "empty COPY export");
    }
    Console.WriteLine("binary COPY import, cancellation and populated and empty exports");
}

static void TestSavepoint(NpgsqlConnection connection)
{
    using var transaction = connection.BeginTransaction(IsolationLevel.ReadCommitted);
    transaction.Save("before_duplicate");
    ExpectSqlState("23505", () => Execute(connection, """
        INSERT INTO npgsql_driver_items SELECT * FROM npgsql_driver_items WHERE id = 10
        """, transaction));
    ExpectSqlState("25P02", () => Scalar<int>(connection, "SELECT 1", transaction));
    transaction.Rollback("before_duplicate");
    Equal(2L, Scalar<long>(connection, "SELECT count(*) FROM npgsql_driver_items", transaction), "savepoint restored transaction");
    transaction.Release("before_duplicate");
    Equal(1, Execute(connection, """
        INSERT INTO npgsql_driver_items
        SELECT 12, token, amount, payload, 'committed' FROM npgsql_driver_items WHERE id = 10
        """, transaction), "insert after error recovery");
    transaction.Commit();
    Console.WriteLine("savepoint recovered SQLSTATEs 23505 and 25P02");
}

static int Execute(NpgsqlConnection connection, string sql, NpgsqlTransaction? transaction = null)
{
    using var command = new NpgsqlCommand(sql, connection, transaction);
    return command.ExecuteNonQuery();
}

static T Scalar<T>(NpgsqlConnection connection, string sql, NpgsqlTransaction? transaction = null)
{
    using var command = new NpgsqlCommand(sql, connection, transaction);
    return (T)command.ExecuteScalar()!;
}

static void ExpectSqlState(string state, Action operation)
{
    try
    {
        operation();
    }
    catch (PostgresException error) when (error.SqlState == state)
    {
        return;
    }
    throw new InvalidOperationException($"Expected SQLSTATE {state}");
}

static void Equal<T>(T expected, T actual, string context)
{
    if (!EqualityComparer<T>.Default.Equals(expected, actual))
        throw new InvalidOperationException($"{context}: expected {expected}, received {actual}");
}
