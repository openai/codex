# Input

```json
{
  "type": "list",
  "children": [
    {
      "type": "list-item",
      "children": [
        {"type": "text", "children": ["A connected item with details"]},
        {
          "type": "list",
          "children": [
            {
              "type": "list-item",
              "children": [
                "A nested bullet that wraps onto another line at this narrow width."
              ]
            },
            {
              "type": "list-item",
              "children": [
                {"type": "text", "children": ["Another level"]},
                {"type": "list", "children": ["Deep detail", "Second detail"]}
              ]
            }
          ]
        }
      ]
    }
  ]
}
```

# Render(45,8) @ 7797e89a20849a1aaa639dee42fb3619ca4200ec2447eacb2083a6016c4bd325

```
 • A connected item with details
    • A nested bullet that wraps onto another
      line at this narrow width.
    • Another level
       • Deep detail
       • Second detail
```

# Render(29,11) narrow @ a251fad5ba2a119ddfad14629af0ea3bc9305565a48f512f11b41cb9adee5b95

```
 • A connected item with
   details
    • A nested bullet that
      wraps onto another line
      at this narrow width.
    • Another level
       • Deep detail
       • Second detail
```

# Render(26,12) narrower @ 6f8ec82f22cb1423f3194bfe7f57eb6329f3b648d33ba2e0bf5cab092583b939

```
 • A connected item with
   details
    • A nested bullet that
      wraps onto another
      line at this narrow
      width.
    • Another level
       • Deep detail
       • Second detail
```
