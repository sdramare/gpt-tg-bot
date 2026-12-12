variable "enable_chat_history" {
  description = "Persist text turns for one hour across Lambda instances"
  type        = bool
  default     = false
}

resource "aws_dynamodb_table" "chat_history" {
  count        = var.enable_chat_history ? 1 : 0
  name         = "${var.function_name}-history"
  billing_mode = "PAY_PER_REQUEST"
  hash_key     = "chat_id"
  range_key    = "turn_id"
  tags         = var.lambda_tags

  attribute {
    name = "chat_id"
    type = "N"
  }

  attribute {
    name = "turn_id"
    type = "S"
  }

  ttl {
    attribute_name = "expires_at"
    enabled        = true
  }
}

resource "aws_iam_role_policy" "chat_history" {
  count = var.enable_chat_history ? 1 : 0
  role  = aws_iam_role.lambda.id
  name  = "${var.function_name}-chat-history"
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect   = "Allow"
      Action   = ["dynamodb:PutItem", "dynamodb:Query"]
      Resource = aws_dynamodb_table.chat_history[0].arn
    }]
  })
}
